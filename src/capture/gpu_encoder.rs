//! Hardware H.264 on Windows. The GPU's video processor scales the captured texture and converts
//! it to NV12, then the GPU's Media Foundation encoder (NVENC, AMF or Quick Sync) encodes it, so
//! frames never leave video memory and the CPU stays free for whatever is being shared.
//!
//! Hardware encoders are asynchronous: they ask for input (METransformNeedInput) and announce output
//! (METransformHaveOutput) as events. A thread of ours waits on those events and sends packets out;
//! the capture thread only submits frames while the encoder has asked for one.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use super::{EncodedPacket, idr_without_sps};
use crate::sender::{KEYFRAME_INTERVAL_SECS, Quality};

/// Nominal_Range bits of D3D11_VIDEO_PROCESSOR_COLOR_SPACE set to 16-235 (studio range), with the
/// other bits left at 0 = BT.601 matrix: the YUV that the viewers' decoder expects.
const STUDIO_RANGE_BT601: u32 = 1 << 4;
/// Media Foundation times are in 100 ns units.
const TICKS_PER_SECOND: u64 = 10_000_000;
/// Top of the -7..=7 range of SetGPUThreadPriority.
const MAX_GPU_THREAD_PRIORITY: i32 = 7;

pub struct Encoder {
    source_size: (u32, u32),
    size: (u32, u32),
    quality: Quality,
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    /// Our copy of the captured frame: the capture's own textures are recycled and not ours to bind.
    input: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    inputs_wanted: Arc<AtomicU32>,
    submitted: Arc<Mutex<VecDeque<Instant>>>,
    started: Instant,
    _device_manager: IMFDXGIDeviceManager,
}

// ponytail: D3D11 (multithread protected) and async MFTs are free-threaded; the encoder itself
// stays on the capture thread, which windows-capture requires to be Send.
unsafe impl Send for Encoder {}

impl Encoder {
    /// Sets up scaling from `source_size` to `size` and an encoder on the same GPU as `device`.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source_size: (u32, u32),
        size: (u32, u32),
        quality: Quality,
        on_packet: Arc<dyn Fn(EncodedPacket) + Send + Sync>,
    ) -> Result<Self> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE).context("MFStartup")?;
            // The encoder uses the device from its own threads while capture uses the context.
            context.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            // Our few copies and conversions go ahead of a game's rendering. Encoding works without it.
            let _ = device.cast::<IDXGIDevice>()?.SetGPUThreadPriority(MAX_GPU_THREAD_PRIORITY);
        }
        let video_device: ID3D11VideoDevice = device.cast().context("no D3D11 video device")?;
        let video_context: ID3D11VideoContext = context.cast().context("no D3D11 video context")?;
        let (enumerator, processor) = video_processor(&video_device, &video_context, source_size, size, quality)?;
        let input = texture(device, source_size, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)?;
        let input_view = input_view(&video_device, &enumerator, &input)?;

        let transform = hardware_encoder(device)?;
        let device_manager = unsafe {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| anyhow!("no DXGI device manager"))?;
            manager.ResetDevice(device, token)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize).context("encoder refused the GPU")?;
            manager
        };
        set_media_types(&transform, size, quality)?;
        let codec = transform.cast::<ICodecAPI>().ok();
        if let Some(codec) = &codec {
            configure(codec, quality);
        }
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let inputs_wanted = Arc::new(AtomicU32::new(0));
        let submitted = Arc::new(Mutex::new(VecDeque::new()));
        let pump = EventPump {
            transform: transform.clone(),
            inputs_wanted: inputs_wanted.clone(),
            submitted: submitted.clone(),
            size,
            on_packet,
        };
        // ponytail: never joined; it ends when Drop shuts the encoder down (GetEvent then fails).
        thread::Builder::new().name("gpu-encoder".into()).spawn(move || pump.run())?;

        Ok(Self {
            source_size,
            size,
            quality,
            device: device.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            input,
            input_view,
            transform,
            codec,
            inputs_wanted,
            submitted,
            started: Instant::now(),
            _device_manager: device_manager,
        })
    }

    pub fn matches(&self, source_size: (u32, u32), size: (u32, u32), quality: Quality) -> bool {
        self.source_size == source_size && self.size == size && self.quality == quality
    }

    /// Scales, converts and submits one frame. Returns false (frame dropped) while the encoder is busy.
    pub fn encode(&mut self, context: &ID3D11DeviceContext, captured: &ID3D11Texture2D, keyframe: bool) -> Result<bool> {
        if self.inputs_wanted.load(Ordering::Acquire) == 0 {
            return Ok(false);
        }
        let (width, height) = self.source_size;
        let region = D3D11_BOX { left: 0, top: 0, front: 0, right: width, bottom: height, back: 1 };
        unsafe { context.CopySubresourceRegion(&self.input, 0, 0, 0, 0, captured, 0, Some(&region)) };

        // ponytail: a new NV12 texture per frame, so one the encoder still reads is never overwritten.
        // Pool them if allocation ever shows up in profiles.
        let nv12 = texture(&self.device, self.size, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET.0)?;
        self.convert(&nv12)?;
        let sample = self.sample(&nv12)?;

        if keyframe && let Some(codec) = &self.codec {
            let _ = unsafe { codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }
        self.inputs_wanted.fetch_sub(1, Ordering::AcqRel);
        self.submitted.lock().unwrap().push_back(Instant::now());
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.context("encoder rejected a frame")?;
        Ok(true)
    }

    /// BGRA input -> scaled NV12 `output`, on the GPU.
    fn convert(&self, output: &ID3D11Texture2D) -> Result<()> {
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut view = None;
        unsafe { self.video_device.CreateVideoProcessorOutputView(output, &self.enumerator, &desc, Some(&mut view))? };
        let view = view.ok_or_else(|| anyhow!("no video processor output view"))?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
            ..Default::default()
        };
        let result = unsafe { self.video_context.VideoProcessorBlt(&self.processor, &view, 0, std::slice::from_ref(&stream)) };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.context("GPU color conversion failed")
    }

    fn sample(&self, nv12: &ID3D11Texture2D) -> Result<IMFSample> {
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12, 0, false)?;
            if let Ok(buffer_2d) = buffer.cast::<IMF2DBuffer>() {
                buffer.SetCurrentLength(buffer_2d.GetContiguousLength()?)?;
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let ticks = self.started.elapsed().as_micros() as u64 * 10;
            sample.SetSampleTime(ticks as i64)?;
            sample.SetSampleDuration((TICKS_PER_SECOND / u64::from(self.quality.fps())) as i64)?;
            Ok(sample)
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
            let _ = unsafe { shutdown.Shutdown() };
        }
    }
}

/// Waits on the encoder's events: counts input requests and sends finished packets out.
struct EventPump {
    transform: IMFTransform,
    inputs_wanted: Arc<AtomicU32>,
    submitted: Arc<Mutex<VecDeque<Instant>>>,
    size: (u32, u32),
    on_packet: Arc<dyn Fn(EncodedPacket) + Send + Sync>,
}

// ponytail: async MFTs must be callable from any thread (Media Foundation requires it of them).
unsafe impl Send for EventPump {}

impl EventPump {
    fn run(self) {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let Ok(events) = self.transform.cast::<IMFMediaEventGenerator>() else {
            eprintln!("[gpu-encoder] encoder has no event generator");
            return;
        };
        // Fails with MF_E_SHUTDOWN once the encoder is dropped, which ends this thread.
        while let Ok(event) = unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
            let Ok(kind) = (unsafe { event.GetType() }) else { continue };
            if kind == METransformNeedInput.0 as u32 {
                self.inputs_wanted.fetch_add(1, Ordering::AcqRel);
            } else if kind == METransformHaveOutput.0 as u32 {
                if let Err(error) = self.send_output() {
                    eprintln!("[gpu-encoder] {error:#}");
                    return;
                }
            }
        }
    }

    fn send_output(&self) -> Result<()> {
        let Some(mut data) = take_output(&self.transform)? else { return Ok(()) };
        let submitted = self.submitted.lock().unwrap().pop_front();
        if idr_without_sps(&data) {
            data = [sequence_header(&self.transform)?, data].concat();
        }
        (self.on_packet)(EncodedPacket {
            data,
            width: self.size.0,
            height: self.size.1,
            encode_time: submitted.map(|at| at.elapsed()).unwrap_or(Duration::ZERO),
        });
        Ok(())
    }
}

/// The first hardware H.264 encoder on the same GPU (adapter) as `device`.
fn hardware_encoder(device: &ID3D11Device) -> Result<IMFTransform> {
    unsafe {
        let luid: LUID = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid;
        let luid_bytes = std::slice::from_raw_parts((&luid as *const LUID).cast::<u8>(), size_of::<LUID>());
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or_else(|| anyhow!("no MF attributes"))?;
        attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, luid_bytes)?;

        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0;
        MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &attributes, &mut list, &mut count)
            .context("listing hardware encoders failed")?;
        if list.is_null() {
            return Err(anyhow!("no hardware H.264 encoder on this GPU"));
        }
        let activates: Vec<Option<IMFActivate>> = std::slice::from_raw_parts_mut(list, count as usize).iter_mut().map(Option::take).collect();
        CoTaskMemFree(Some(list as *const _));

        let transform = activates
            .into_iter()
            .flatten()
            .find_map(|activate| activate.ActivateObject::<IMFTransform>().ok())
            .ok_or_else(|| anyhow!("no hardware H.264 encoder on this GPU"))?;
        transform.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        Ok(transform)
    }
}

/// H.264 Baseline out (what viewers decode), NV12 in, at `size` and the preset's frame rate.
fn set_media_types(transform: &IMFTransform, (width, height): (u32, u32), quality: Quality) -> Result<()> {
    let frame_size = (u64::from(width) << 32) | u64::from(height);
    let frame_rate = (u64::from(quality.fps()) << 32) | 1;
    unsafe {
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, quality.bitrate_bps())?;
        output.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        output.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
        transform.SetOutputType(0, &output, 0).context("encoder refused H.264 output")?;

        let input = MFCreateMediaType()?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        input.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        input.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        transform.SetInputType(0, &input, 0).context("encoder refused NV12 input")?;
    }
    Ok(())
}

/// Constant bitrate, low latency, no B-frames, periodic keyframes. Encoders that lack a setting
/// keep their default, so failures are ignored.
fn configure(codec: &ICodecAPI, quality: Quality) {
    let settings = [
        (CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32)),
        (CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(quality.bitrate_bps())),
        (CODECAPI_AVLowLatencyMode, VARIANT::from(true)),
        (CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32)),
        (CODECAPI_AVEncMPVGOPSize, VARIANT::from(quality.fps() * KEYFRAME_INTERVAL_SECS)),
    ];
    for (setting, value) in &settings {
        let _ = unsafe { codec.SetValue(setting, value) };
    }
}

/// Takes one finished packet. None when there was nothing to take (or the format was renegotiated).
fn take_output(transform: &IMFTransform) -> Result<Option<Vec<u8>>> {
    let info = unsafe { transform.GetOutputStreamInfo(0)? };
    let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
    let our_sample = if info.dwFlags & provides == 0 {
        let sample = unsafe { MFCreateSample()? };
        unsafe { sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)? };
        Some(sample)
    } else {
        None
    };
    let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(our_sample),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0;
    let result = unsafe { transform.ProcessOutput(0, &mut buffers, &mut status) };
    let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
    drop(unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) });
    match result {
        Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
            unsafe {
                let output = transform.GetOutputAvailableType(0, 0)?;
                transform.SetOutputType(0, &output, 0)?;
            }
            return Ok(None);
        }
        result => result.context("encoder output failed")?,
    }
    let Some(sample) = sample else { return Ok(None) };
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&mut data, None, Some(&mut length))?;
        let packet = std::slice::from_raw_parts(data, length as usize).to_vec();
        buffer.Unlock()?;
        Ok(Some(packet))
    }
}

/// SPS and PPS (Annex B) from the encoder's output type.
fn sequence_header(transform: &IMFTransform) -> Result<Vec<u8>> {
    unsafe {
        let output = transform.GetOutputCurrentType(0)?;
        let size = output.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).context("encoder gave no SPS/PPS")?;
        let mut header = vec![0; size as usize];
        output.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
        Ok(header)
    }
}

fn video_processor(
    video_device: &ID3D11VideoDevice,
    video_context: &ID3D11VideoContext,
    (source_width, source_height): (u32, u32),
    (width, height): (u32, u32),
    quality: Quality,
) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
    let rate = DXGI_RATIONAL { Numerator: quality.fps(), Denominator: 1 };
    let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: rate,
        InputWidth: source_width,
        InputHeight: source_height,
        OutputFrameRate: rate,
        OutputWidth: width,
        OutputHeight: height,
        Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    };
    unsafe {
        let enumerator = video_device.CreateVideoProcessorEnumerator(&desc).context("GPU has no video processor")?;
        let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
        video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        // Full-range RGB in, studio-range BT.601 out.
        video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
        video_context.VideoProcessorSetOutputColorSpace(&processor, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: STUDIO_RANGE_BT601 });
        Ok((enumerator, processor))
    }
}

fn input_view(
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    input: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorInputView> {
    let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: 0,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
    };
    let mut view = None;
    unsafe { video_device.CreateVideoProcessorInputView(input, enumerator, &desc, Some(&mut view))? };
    view.ok_or_else(|| anyhow!("no video processor input view"))
}

fn texture(device: &ID3D11Device, (width, height): (u32, u32), format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT, bind: i32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.ok_or_else(|| anyhow!("texture creation failed"))
}
