//! Audio on Windows: microphone and playback through cpal (WASAPI), and the sound of every
//! other app through WASAPI process loopback, which can leave our own process out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use super::{AudioChunk, Mixer, Resampler, SAMPLE_RATE, Track};

/// Stops its stream when dropped.
pub struct AudioHandle {
    stop: Arc<AtomicBool>,
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// What a stream thread does after setup succeeded, until stopped.
type Runner = Box<dyn FnOnce(&AtomicBool)>;

/// Audio objects must stay on the thread that made them, so each one gets a thread that
/// sets it up, reports the result, then runs until the handle is dropped.
fn spawn<F>(name: &str, setup: F) -> Result<AudioHandle>
where
    F: FnOnce() -> Result<Runner> + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
    thread::Builder::new()
        .name(name.into())
        .spawn(move || match setup() {
            Ok(run) => {
                let _ = ready_tx.send(Ok(()));
                run(&thread_stop);
            }
            Err(error) => {
                let _ = ready_tx.send(Err(error));
            }
        })
        .context("spawning audio thread")?;
    ready_rx.recv().context("audio thread exited during setup")??;
    Ok(AudioHandle { stop })
}

/// cpal plays or records on its own; we only keep the stream alive.
fn keep_until_stopped(stream: cpal::Stream) -> Runner {
    Box::new(move |stop| {
        while !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
        drop(stream);
    })
}

/// Plays the mix of every remote track on the default output.
pub fn start_playback(mixer: Arc<Mixer>) -> Result<AudioHandle> {
    spawn("audio-playback", move || {
        let device = cpal::default_host().default_output_device().context("no audio output device")?;
        // Output streams convert any format, so we can always ask for ours.
        let config = cpal::StreamConfig {
            channels: 2,
            sample_rate: SAMPLE_RATE,
            buffer_size: cpal::BufferSize::Default,
        };
        let stream = device.build_output_stream::<f32, _, _>(
            config,
            move |out, _| mixer.mix_into(out),
            |error| eprintln!("[audio] playback error: {error}"),
            None,
        )?;
        stream.play()?;
        Ok(keep_until_stopped(stream))
    })
}

/// Streams the default microphone as voice.
pub fn start_mic(out: Sender<AudioChunk>) -> Result<AudioHandle> {
    spawn("audio-mic", move || {
        let device = cpal::default_host().default_input_device().context("no microphone")?;
        // Capture streams only take the device's own format: convert after.
        let supported = device.default_input_config()?;
        let channels = supported.channels() as usize;
        let mut to_voice = Resampler::new(supported.sample_rate());
        let config = supported.config();
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => device.build_input_stream::<f32, _, _>(
                config,
                move |input, _| send_voice(&mut to_voice, input.iter().copied(), channels, &out),
                |error| eprintln!("[audio] microphone error: {error}"),
                None,
            )?,
            cpal::SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
                config,
                move |input, _| {
                    let samples = input.iter().map(|&s| f32::from(s) / 32_768.0);
                    send_voice(&mut to_voice, samples, channels, &out);
                },
                |error| eprintln!("[audio] microphone error: {error}"),
                None,
            )?,
            other => return Err(anyhow!("unsupported microphone sample format {other}")),
        };
        stream.play()?;
        Ok(keep_until_stopped(stream))
    })
}

/// Downmixes interleaved device samples to mono, converts to 48 kHz and sends them.
fn send_voice(resampler: &mut Resampler, samples: impl Iterator<Item = f32>, channels: usize, out: &Sender<AudioChunk>) {
    let samples: Vec<f32> = samples.collect();
    let mono: Vec<f32> = samples
        .chunks_exact(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect();
    let _ = out.send(AudioChunk {
        track: Track::Voice,
        samples: resampler.process(&mono),
    });
}

/// Streams what every other app plays, through process loopback excluding our own process
/// tree. Needs Windows 10 2004 or newer.
pub fn start_system_audio(out: Sender<AudioChunk>) -> Result<AudioHandle> {
    spawn("audio-system", move || {
        let capture = loopback::ProcessLoopback::start().context("system audio capture needs Windows 10 2004 or newer")?;
        Ok(Box::new(move |stop: &AtomicBool| {
            if let Err(error) = capture.run(&out, stop) {
                eprintln!("[audio] system audio capture stopped: {error:#}");
            }
        }))
    })
}

mod loopback {
    //! WASAPI process loopback (the ApplicationLoopback sample from Microsoft, in Rust).

    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Sender, SyncSender};
    use std::time::Duration;

    use anyhow::{Context, Result};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS,
        AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
        IAudioClient, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        WAVE_FORMAT_PCM, WAVEFORMATEX,
    };
    use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
    use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, IAgileObject, IAgileObject_Impl};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::core::{HRESULT, IUnknown, Interface, Ref};
    use windows_core::implement;

    use super::super::{AudioChunk, SAMPLE_RATE, Track};

    const CHANNELS: u16 = 2;
    const BITS: u16 = 16;
    /// 20 ms, in the 100 ns units WASAPI uses.
    const BUFFER_DURATION: i64 = 200_000;
    const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct ActivationDone {
        done: SyncSender<()>,
    }

    impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationDone_Impl {
        fn ActivateCompleted(&self, _operation: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
            let _ = self.done.send(());
            Ok(())
        }
    }

    impl IAgileObject_Impl for ActivationDone_Impl {}

    pub struct ProcessLoopback {
        client: IAudioClient,
        capture: IAudioCaptureClient,
        event: HANDLE,
    }

    impl ProcessLoopback {
        pub fn start() -> Result<Self> {
            unsafe {
                // Activation completes on a COM worker thread; this thread only waits for it.
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let client = activate()?;
                let format = WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_PCM as u16,
                    nChannels: CHANNELS,
                    nSamplesPerSec: SAMPLE_RATE,
                    nAvgBytesPerSec: SAMPLE_RATE * u32::from(CHANNELS * BITS / 8),
                    nBlockAlign: CHANNELS * BITS / 8,
                    wBitsPerSample: BITS,
                    cbSize: 0,
                };
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    BUFFER_DURATION,
                    0,
                    &format,
                    None,
                )?;
                let event = CreateEventW(None, false, false, None)?;
                client.SetEventHandle(event)?;
                let capture: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                Ok(Self { client, capture, event })
            }
        }

        /// Reads until `out` is closed, on the calling thread.
        pub fn run(&self, out: &Sender<AudioChunk>, stop: &AtomicBool) -> Result<()> {
            while !stop.load(Ordering::Relaxed) {
                if unsafe { WaitForSingleObject(self.event, 100) } != WAIT_OBJECT_0 {
                    continue;
                }
                let samples = unsafe { self.read_available()? };
                if !samples.is_empty() && out.send(AudioChunk { track: Track::ScreenAudio, samples }).is_err() {
                    break;
                }
            }
            Ok(())
        }

        unsafe fn read_available(&self) -> Result<Vec<f32>> {
            let mut samples = Vec::new();
            unsafe {
                while self.capture.GetNextPacketSize()? > 0 {
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let count = frames as usize * usize::from(CHANNELS);
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        samples.extend(std::iter::repeat_n(0.0, count));
                    } else {
                        let pcm = std::slice::from_raw_parts(data as *const i16, count);
                        samples.extend(pcm.iter().map(|&s| f32::from(s) / 32_768.0));
                    }
                    self.capture.ReleaseBuffer(frames)?;
                }
            }
            Ok(samples)
        }
    }

    impl Drop for ProcessLoopback {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
                let _ = CloseHandle(self.event);
            }
        }
    }

    unsafe fn activate() -> Result<IAudioClient> {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: std::process::id(),
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        let blob = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: &mut params as *mut _ as *mut u8,
                        },
                    },
                }),
            },
        };
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let handler: IActivateAudioInterfaceCompletionHandler = ActivationDone { done: done_tx }.into();
        unsafe {
            let operation = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&blob),
                &handler,
            )?;
            done_rx.recv_timeout(ACTIVATION_TIMEOUT).context("audio activation timed out")?;
            let mut result = HRESULT(0);
            let mut activated: Option<IUnknown> = None;
            operation.GetActivateResult(&mut result, &mut activated)?;
            result.ok()?;
            Ok(activated.context("no audio client")?.cast()?)
        }
    }
}
