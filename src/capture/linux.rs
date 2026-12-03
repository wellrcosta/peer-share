//! Screen capture on Linux through the XDG ScreenCast portal + PipeWire (works on Wayland and X11).

use std::os::fd::OwnedFd;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread;

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use pipewire as pw;
use pw::spa;
use pw::spa::param::video::VideoFormat;

use super::{Frame, Source};

const BYTES_PER_PIXEL: usize = 4;

/// Stops the capture when dropped.
pub struct CaptureHandle {
    quit: pw::channel::Sender<()>,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        // Not joined on purpose: the thread may still be blocked in the portal picker.
        let _ = self.quit.send(());
    }
}

/// The portal shows its own picker, so there is nothing to list.
pub fn list_sources() -> Option<Vec<Source>> {
    None
}

/// Opens the system screen picker and streams frames until the handle is dropped.
/// Frames are dropped (not queued) when the consumer is busy, to keep latency low.
pub fn start(
    _source: Option<Source>,
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    on_error: impl Fn(String) + Send + 'static,
    _gpu: super::GpuEncode,
) -> CaptureHandle {
    let (quit_tx, quit_rx) = pw::channel::channel();
    thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            if let Err(error) = run(frames, recycled, quit_rx) {
                on_error(format!("{error:#}"));
            }
        })
        .expect("failed to spawn capture thread");
    CaptureHandle { quit: quit_tx }
}

fn run(frames: SyncSender<Frame>, recycled: Receiver<Vec<u8>>, quit: pw::channel::Receiver<()>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    // The portal session must outlive the PipeWire stream, so keep it in scope.
    let (_proxy, _session, node_id, fd) = runtime.block_on(open_portal())?;
    stream_frames(node_id, fd, frames, recycled, quit)
}

async fn open_portal() -> Result<(Screencast, ashpd::desktop::Session<Screencast>, u32, OwnedFd)> {
    let proxy = Screencast::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                .set_multiple(false)
                .set_persist_mode(PersistMode::DoNot),
        )
        .await?;

    let response = proxy
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("screen selection was cancelled")?;
    let node_id = response
        .streams()
        .first()
        .ok_or_else(|| anyhow!("no screen selected"))?
        .pipe_wire_node_id();
    let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await?;
    Ok((proxy, session, node_id, fd))
}

struct StreamState {
    width: usize,
    height: usize,
    supported_format: bool,
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    spare: Option<Vec<u8>>,
}

fn stream_frames(
    node_id: u32,
    fd: OwnedFd,
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    quit: pw::channel::Receiver<()>,
) -> Result<()> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextBox::new(main_loop.loop_(), None)?;
    let core = context.connect_fd(fd, None)?;

    let quit_loop = main_loop.downgrade();
    let _quit = quit.attach(main_loop.loop_(), move |()| {
        if let Some(main_loop) = quit_loop.upgrade() {
            main_loop.quit();
        }
    });

    let stream = pw::stream::StreamBox::new(
        &core,
        "peer-share",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let state = StreamState {
        width: 0,
        height: 0,
        supported_format: false,
        frames,
        recycled,
        spare: None,
    };

    let ended_loop = main_loop.downgrade();
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, _, new| {
            let ended = matches!(new, pw::stream::StreamState::Unconnected | pw::stream::StreamState::Error(_));
            if ended && let Some(main_loop) = ended_loop.upgrade() {
                main_loop.quit();
            }
        })
        .param_changed(on_format_changed)
        .process(on_frame)
        .register()?;

    let format_bytes = serialize_format_offer()?;
    let mut params = [spa::pod::Pod::from_bytes(&format_bytes).ok_or_else(|| anyhow!("invalid format pod"))?];
    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    main_loop.run();
    Ok(())
}

fn on_format_changed(_: &pw::stream::Stream, state: &mut StreamState, id: u32, param: Option<&spa::pod::Pod>) {
    let Some(param) = param else { return };
    if id != spa::param::ParamType::Format.as_raw() {
        return;
    }
    let mut info = spa::param::video::VideoInfoRaw::default();
    if info.parse(param).is_err() {
        return;
    }
    state.width = info.size().width as usize;
    state.height = info.size().height as usize;
    state.supported_format = matches!(info.format(), VideoFormat::BGRx | VideoFormat::BGRA);
}

fn on_frame(stream: &pw::stream::Stream, state: &mut StreamState) {
    let Some(mut buffer) = stream.dequeue_buffer() else { return };
    if !state.supported_format || state.width == 0 {
        return;
    }
    let Some(data) = buffer.datas_mut().first_mut() else { return };

    let chunk = data.chunk();
    let offset = chunk.offset() as usize;
    let row_bytes = state.width * BYTES_PER_PIXEL;
    let stride = match chunk.stride() {
        stride if stride > 0 => stride as usize,
        _ => row_bytes,
    };
    // Size 0 means a cursor/metadata-only update: nothing new to encode.
    if chunk.size() == 0 {
        return;
    }
    let Some(bytes) = data.data() else { return }; // DMA-BUF would land here; we only offer SHM formats.
    let needed = offset + stride * (state.height - 1) + row_bytes;
    if bytes.len() < needed {
        return;
    }

    let mut packed = state.spare.take().or_else(|| state.recycled.try_recv().ok()).unwrap_or_default();
    packed.clear();
    packed.reserve(row_bytes * state.height);
    for row in bytes[offset..].chunks(stride).take(state.height) {
        packed.extend_from_slice(&row[..row_bytes]);
    }

    let frame = Frame {
        preview_only: false,
        width: state.width as u32,
        height: state.height as u32,
        data: packed,
    };
    match state.frames.try_send(frame) {
        Ok(()) => {}
        Err(TrySendError::Full(frame)) => state.spare = Some(frame.data), // encoder busy: drop frame, keep buffer
        Err(TrySendError::Disconnected(_)) => {}                           // pipeline gone; handle drop quits the loop
    }
}

/// Offers only packed 32-bit BGR formats in shared memory, which every compositor supports.
fn serialize_format_offer() -> Result<Vec<u8>> {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::utils::{Fraction, Rectangle};

    let object = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle { width: 1920, height: 1080 },
            Rectangle { width: 1, height: 1 },
            Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 1000, denom: 1 }
        ),
    );
    let (cursor, _) = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )?;
    Ok(cursor.into_inner())
}
