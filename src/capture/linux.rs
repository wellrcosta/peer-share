//! Screen and camera capture on Linux through the XDG ScreenCast and Camera portals + PipeWire
//! (works on Wayland and X11).

use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::LazyLock;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread;

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::{PersistMode, Session};
use ashpd::desktop::camera::Camera;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use pipewire as pw;
use pw::spa;
use pw::spa::param::video::VideoFormat;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

use super::{Frame, Source};

const BYTES_PER_PIXEL: usize = 4;

/// Lives as long as the app: ashpd keeps one global D-Bus connection, served by the runtime that
/// first opened it. With a runtime per share, every share after the first waited forever.
static PORTAL_RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("portal")
        .enable_all()
        .build()
        .expect("failed to start the portal runtime")
});

#[derive(Clone, Copy)]
enum Kind {
    Screen,
    Camera,
}

/// Stops the capture when dropped.
pub struct CaptureHandle {
    quit: pw::channel::Sender<()>,
    /// Closes the system picker, if still open, when dropped.
    _picker: oneshot::Sender<()>,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        // Not joined on purpose: the thread may still be waiting for the portal.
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
    spawn(Kind::Screen, frames, recycled, on_error)
}

/// Asks the system for camera access and streams the default camera until the handle is dropped.
pub fn start_camera(
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    on_error: impl Fn(String) + Send + 'static,
) -> CaptureHandle {
    spawn(Kind::Camera, frames, recycled, on_error)
}

fn spawn(
    kind: Kind,
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    on_error: impl Fn(String) + Send + 'static,
) -> CaptureHandle {
    let (quit_tx, quit_rx) = pw::channel::channel();
    let (picker_tx, picker_rx) = oneshot::channel();
    thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            if let Err(error) = run(kind, frames, recycled, quit_rx, picker_rx) {
                on_error(format!("{error:#}"));
            }
        })
        .expect("failed to spawn capture thread");
    CaptureHandle { quit: quit_tx, _picker: picker_tx }
}

fn run(
    kind: Kind,
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    quit: pw::channel::Receiver<()>,
    stopped: oneshot::Receiver<()>,
) -> Result<()> {
    match kind {
        Kind::Screen => {
            let Some((session, node_id, fd)) = PORTAL_RUNTIME.block_on(open_portal(stopped))? else {
                return Ok(());
            };
            let result = stream_frames(kind, Some(node_id), fd, frames, recycled, quit);
            // Without this the desktop keeps recording: the D-Bus connection outlives the share.
            let _ = PORTAL_RUNTIME.block_on(session.close());
            result
        }
        // The camera remote only holds cameras; PipeWire links us to the default one.
        Kind::Camera => {
            let fd = PORTAL_RUNTIME.block_on(open_camera_portal())?;
            stream_frames(kind, None, fd, frames, recycled, quit)
        }
    }
}

async fn open_camera_portal() -> Result<OwnedFd> {
    let camera = Camera::new().await.context("camera portal unavailable")?;
    if !camera.is_present().await? {
        return Err(anyhow!("No camera found"));
    }
    camera.request_access(Default::default()).await?.response().context("camera access was denied")?;
    Ok(camera.open_pipe_wire_remote(Default::default()).await?)
}

/// Returns None when the share was stopped with the picker still open.
async fn open_portal(stopped: oneshot::Receiver<()>) -> Result<Option<(Session<Screencast>, u32, OwnedFd)>> {
    let proxy = Screencast::new().await.context("screen sharing portal unavailable")?;
    let session = proxy.create_session(Default::default()).await?;
    let picked = tokio::select! {
        biased;
        _ = stopped => Ok(None),
        picked = pick_screen(&proxy, &session) => picked.map(Some),
    };
    if !matches!(picked, Ok(Some(_))) {
        let _ = session.close().await;
    }
    Ok(picked?.map(|(node_id, fd)| (session, node_id, fd)))
}

async fn pick_screen(proxy: &Screencast, session: &Session<Screencast>) -> Result<(u32, OwnedFd)> {
    proxy
        .select_sources(
            session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                .set_multiple(false)
                .set_persist_mode(PersistMode::DoNot),
        )
        .await?;

    let response = proxy
        .start(session, None, Default::default())
        .await?
        .response()
        .context("screen selection was cancelled")?;
    let node_id = response
        .streams()
        .first()
        .ok_or_else(|| anyhow!("no screen selected"))?
        .pipe_wire_node_id();
    let fd = proxy.open_pipe_wire_remote(session, Default::default()).await?;
    Ok((node_id, fd))
}

struct StreamState {
    width: usize,
    height: usize,
    /// None until PipeWire settles on a format we can read.
    format: Option<VideoFormat>,
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    spare: Option<Vec<u8>>,
}

fn stream_frames(
    kind: Kind,
    node_id: Option<u32>,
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
            *pw::keys::MEDIA_ROLE => match kind {
                Kind::Screen => "Screen",
                Kind::Camera => "Camera",
            },
        },
    )?;

    let state = StreamState {
        width: 0,
        height: 0,
        format: None,
        frames,
        recycled,
        spare: None,
    };

    let ended_loop = main_loop.downgrade();
    let stream_error = Rc::new(RefCell::new(None));
    let error_slot = stream_error.clone();
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, _, new| {
            if let pw::stream::StreamState::Error(message) = &new {
                *error_slot.borrow_mut() = Some(message.clone());
            }
            let ended = matches!(new, pw::stream::StreamState::Unconnected | pw::stream::StreamState::Error(_));
            if ended && let Some(main_loop) = ended_loop.upgrade() {
                main_loop.quit();
            }
        })
        .param_changed(on_format_changed)
        .process(on_frame)
        .register()?;

    let mut pods = vec![serialize(format_offer())?];
    if let Kind::Camera = kind {
        pods.push(serialize(mapped_memory_buffers())?);
    }
    let mut params = pods
        .iter()
        .map(|bytes| spa::pod::Pod::from_bytes(bytes).ok_or_else(|| anyhow!("invalid param pod")))
        .collect::<Result<Vec<_>>>()?;
    stream.connect(
        spa::utils::Direction::Input,
        node_id,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    main_loop.run();
    match stream_error.take() {
        Some(message) => Err(anyhow!("screen or camera stream failed: {message}")),
        None => Ok(()),
    }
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
    state.format = Some(info.format()).filter(|format| matches!(*format, VideoFormat::BGRx | VideoFormat::BGRA | VideoFormat::YUY2));
}

fn on_frame(stream: &pw::stream::Stream, state: &mut StreamState) {
    let Some(mut buffer) = stream.dequeue_buffer() else { return };
    let Some(format) = state.format.filter(|_| state.width > 0) else { return };
    let Some(data) = buffer.datas_mut().first_mut() else { return };

    let chunk = data.chunk();
    let offset = chunk.offset() as usize;
    let source_bytes_per_pixel = if format == VideoFormat::YUY2 { 2 } else { BYTES_PER_PIXEL };
    let row_bytes = state.width * source_bytes_per_pixel;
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
    packed.reserve(state.width * BYTES_PER_PIXEL * state.height);
    for row in bytes[offset..].chunks(stride).take(state.height) {
        let row = &row[..row_bytes];
        if format == VideoFormat::YUY2 {
            yuy2_to_bgrx(row, &mut packed);
        } else {
            packed.extend_from_slice(row);
        }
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

/// Converts one row of YUY2 (Y0 U Y1 V, BT.601 limited range, what webcams send) to BGRx.
fn yuy2_to_bgrx(row: &[u8], out: &mut Vec<u8>) {
    for pair in row.chunks_exact(4) {
        let (u, v) = (pair[1] as i32 - 128, pair[3] as i32 - 128);
        for y in [pair[0], pair[2]] {
            let luma = 298 * (y as i32 - 16) + 128;
            let channel = |value: i32| (value >> 8).clamp(0, 255) as u8;
            out.extend_from_slice(&[channel(luma + 516 * u), channel(luma - 100 * u - 208 * v), channel(luma + 409 * v), 255]);
        }
    }
}

/// Offers packed 32-bit BGR (screens; every compositor supports it) and YUY2 (webcams), in
/// shared memory. A webcam picks its first matching mode, which is its preferred one.
// ponytail: webcams send HD at 30 fps only as MJPEG, which needs a JPEG decoder; YUY2 caps most at 640x480@30.
fn format_offer() -> spa::pod::Object {
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::utils::{Fraction, Rectangle};

    spa::pod::object!(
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
            VideoFormat::BGRA,
            VideoFormat::YUY2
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
    )
}

/// Webcams (V4L2) hand out DMA-BUFs unless told otherwise, which we cannot read; this asks for
/// plain mapped memory instead.
fn mapped_memory_buffers() -> spa::pod::Object {
    use spa::utils::{Choice, ChoiceEnum, ChoiceFlags};

    let mem_ptr = 1 << spa::sys::SPA_DATA_MemPtr;
    let data_type = Choice(ChoiceFlags::empty(), ChoiceEnum::Flags { default: mem_ptr, flags: vec![mem_ptr] });
    spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![spa::pod::Property {
            key: spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: spa::pod::PropertyFlags::empty(),
            value: spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(data_type)),
        }],
    }
}

fn serialize(object: spa::pod::Object) -> Result<Vec<u8>> {
    let (cursor, _) = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::yuy2_to_bgrx;

    #[test]
    #[ignore = "needs a camera and the camera portal"]
    fn streams_frames_from_the_default_camera() {
        let (frames_tx, frames_rx) = std::sync::mpsc::sync_channel(1);
        let (_recycle_tx, recycle_rx) = std::sync::mpsc::channel();
        let (error_tx, error_rx) = std::sync::mpsc::channel();
        let _camera = super::start_camera(frames_tx, recycle_rx, move |error| error_tx.send(error).unwrap());
        let frame = frames_rx.recv_timeout(std::time::Duration::from_secs(10));
        let error = error_rx.recv_timeout(std::time::Duration::from_millis(200));
        let frame = frame.unwrap_or_else(|_| panic!("no camera frame within 10 s: {error:?}"));
        assert_eq!(frame.data.len(), frame.width as usize * frame.height as usize * 4);
        println!("camera frame {}x{}", frame.width, frame.height);
    }

    #[test]
    #[ignore = "needs a desktop session with the screen sharing portal"]
    fn portal_answers_again_after_the_first_share_ended() {
        for attempt in 1..=2 {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            // Stopped before the picker: opens and closes a portal session without user input.
            std::thread::spawn(move || {
                let (stop, stopped) = tokio::sync::oneshot::channel();
                drop(stop);
                let opened = super::PORTAL_RUNTIME.block_on(super::open_portal(stopped));
                done_tx.send(opened.map(|_| ())).unwrap();
            });
            let result = done_rx.recv_timeout(std::time::Duration::from_secs(5));
            result.unwrap_or_else(|_| panic!("portal hung on attempt {attempt}")).unwrap();
        }
    }

    #[test]
    fn converts_yuy2_black_white_and_red() {
        let mut out = Vec::new();
        // Black then white sharing neutral chroma; then two pixels of pure red (Y 81, U 90, V 240).
        yuy2_to_bgrx(&[16, 128, 235, 128, 81, 90, 81, 240], &mut out);
        assert_eq!(&out[..8], &[0, 0, 0, 255, 255, 255, 255, 255]);
        let red = &out[8..12];
        assert!(red[0] < 5 && red[1] < 5 && red[2] > 250, "{red:?}");
    }
}
