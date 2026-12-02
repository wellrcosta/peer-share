//! Audio on Linux through PipeWire: playback, microphone, and the sound of every other app.
//! PipeWire converts rate and channels for us, so every stream here is 48 kHz float.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::Arc;
use std::thread;

use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::spa;
use pw::types::ObjectType;

use super::{AudioChunk, Mixer, SAMPLE_RATE, Track};

const BYTES_PER_SAMPLE: usize = 4;
/// ~20 ms per PipeWire cycle for our streams: low latency without waking up too often.
const NODE_LATENCY: &str = "960/48000";

/// Stops its PipeWire stream when dropped.
pub struct AudioHandle {
    quit: pw::channel::Sender<()>,
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        let _ = self.quit.send(());
    }
}

/// Plays the mix of every remote track on the default output.
pub fn start_playback(mixer: Arc<Mixer>) -> Result<AudioHandle> {
    spawn("audio-playback", move |session| {
        let stream = pw::stream::StreamRc::new(
            session.core.clone(),
            "peer-share-playback",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::MEDIA_ROLE => "Communication",
                *pw::keys::NODE_LATENCY => NODE_LATENCY,
            },
        )?;
        let _listener = stream
            .add_local_listener_with_user_data(Vec::<f32>::new())
            .process(move |stream, scratch| fill_playback(stream, &mixer, scratch))
            .register()?;
        connect(&stream, spa::utils::Direction::Output, 2, pw::stream::StreamFlags::AUTOCONNECT)?;
        session.run();
        Ok(())
    })
}

fn fill_playback(stream: &pw::stream::Stream, mixer: &Mixer, scratch: &mut Vec<f32>) {
    let Some(mut buffer) = stream.dequeue_buffer() else { return };
    let requested = buffer.requested() as usize;
    let Some(data) = buffer.datas_mut().first_mut() else { return };
    let stride = BYTES_PER_SAMPLE * 2;
    let frames = {
        let Some(bytes) = data.data() else { return };
        let mut frames = bytes.len() / stride;
        if requested > 0 {
            frames = frames.min(requested);
        }
        scratch.resize(frames * 2, 0.0);
        mixer.mix_into(scratch);
        for (target, sample) in bytes.chunks_exact_mut(BYTES_PER_SAMPLE).zip(scratch.iter()) {
            target.copy_from_slice(&sample.to_le_bytes());
        }
        frames
    };
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = stride as i32;
    *chunk.size_mut() = (frames * stride) as u32;
}

/// Streams the default microphone as voice.
pub fn start_mic(out: Sender<AudioChunk>) -> Result<AudioHandle> {
    spawn("audio-mic", move |session| {
        let stream = capture_stream(session, "peer-share-mic", "Communication")?;
        let _listener = stream
            .add_local_listener_with_user_data(out)
            .process(|stream, out| send_captured(stream, Track::Voice, out))
            .register()?;
        connect(&stream, spa::utils::Direction::Input, 1, pw::stream::StreamFlags::AUTOCONNECT)?;
        session.run();
        Ok(())
    })
}

/// Streams what every other app plays. Our own playback is left out, otherwise people
/// would hear themselves echoed back through whoever shares audio.
pub fn start_system_audio(out: Sender<AudioChunk>) -> Result<AudioHandle> {
    spawn("audio-system", move |session| {
        let node_name = format!("peer-share-system-audio-{}", std::process::id());
        let stream = capture_stream(session, &node_name, "Screen")?;
        let _listener = stream
            .add_local_listener_with_user_data(out)
            .process(|stream, out| send_captured(stream, Track::ScreenAudio, out))
            .register()?;
        // No AUTOCONNECT: the linker below wires each app to us instead of the session manager.
        connect(&stream, spa::utils::Direction::Input, 2, pw::stream::StreamFlags::empty())?;

        let linker = Rc::new(RefCell::new(Linker::new(session.core.clone(), node_name)));
        let registry = session.core.get_registry_rc()?;
        let on_global = linker.clone();
        let on_remove = linker.clone();
        let _registry_listener = registry
            .add_listener_local()
            .global(move |global| on_global.borrow_mut().add_global(global))
            .global_remove(move |id| on_remove.borrow_mut().remove_global(id))
            .register();
        session.run();
        Ok(())
    })
}

fn capture_stream(session: &Session, name: &str, role: &str) -> Result<pw::stream::StreamRc> {
    Ok(pw::stream::StreamRc::new(
        session.core.clone(),
        name,
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => role,
            *pw::keys::NODE_NAME => name,
            *pw::keys::NODE_LATENCY => NODE_LATENCY,
        },
    )?)
}

fn send_captured(stream: &pw::stream::Stream, track: Track, out: &Sender<AudioChunk>) {
    let Some(mut buffer) = stream.dequeue_buffer() else { return };
    let Some(data) = buffer.datas_mut().first_mut() else { return };
    let offset = data.chunk().offset() as usize;
    let size = data.chunk().size() as usize;
    let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset + size)) else { return };
    let samples = bytes
        .chunks_exact(BYTES_PER_SAMPLE)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let _ = out.send(AudioChunk { track, samples });
}

fn connect(
    stream: &pw::stream::Stream,
    direction: spa::utils::Direction,
    channels: u32,
    flags: pw::stream::StreamFlags,
) -> Result<()> {
    let format = audio_format(channels)?;
    let mut params = [spa::pod::Pod::from_bytes(&format).ok_or_else(|| anyhow!("invalid audio format pod"))?];
    stream.connect(direction, None, flags | pw::stream::StreamFlags::MAP_BUFFERS, &mut params)?;
    Ok(())
}

fn audio_format(channels: u32) -> Result<Vec<u8>> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(channels);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    if channels == 1 {
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
    } else {
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    }
    info.set_position(position);
    let (cursor, _) = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )?;
    Ok(cursor.into_inner())
}

/// Links the audio output of every app except ours into our capture node.
struct Linker {
    core: pw::core::CoreRc,
    our_node_name: String,
    our_node: Option<u32>,
    /// PipeWire clients (connections) opened by this process.
    our_clients: HashSet<u32>,
    /// App playback nodes and the client that owns each.
    app_outputs: HashMap<u32, u32>,
    ports: HashMap<u32, Port>,
    /// Links made, by the app port they start from.
    links: HashMap<u32, Vec<pw::link::Link>>,
}

struct Port {
    node: u32,
    is_output: bool,
    channel: String,
}

impl Linker {
    fn new(core: pw::core::CoreRc, our_node_name: String) -> Self {
        Self {
            core,
            our_node_name,
            our_node: None,
            our_clients: HashSet::new(),
            app_outputs: HashMap::new(),
            ports: HashMap::new(),
            links: HashMap::new(),
        }
    }

    fn add_global(&mut self, global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>) {
        let Some(props) = global.props else { return };
        match global.type_ {
            ObjectType::Client => {
                if props.get("pipewire.sec.pid") == Some(std::process::id().to_string().as_str()) {
                    self.our_clients.insert(global.id);
                }
            }
            ObjectType::Node => {
                if props.get(*pw::keys::NODE_NAME) == Some(self.our_node_name.as_str()) {
                    self.our_node = Some(global.id);
                } else if props.get(*pw::keys::MEDIA_CLASS) == Some("Stream/Output/Audio")
                    && let Some(client) = props.get(*pw::keys::CLIENT_ID).and_then(|id| id.parse().ok())
                {
                    self.app_outputs.insert(global.id, client);
                }
            }
            ObjectType::Port => {
                let node = props.get(*pw::keys::NODE_ID).and_then(|id| id.parse().ok());
                if let Some(node) = node
                    && props.get(*pw::keys::PORT_MONITOR) != Some("true")
                {
                    self.ports.insert(
                        global.id,
                        Port {
                            node,
                            is_output: props.get(*pw::keys::PORT_DIRECTION) == Some("out"),
                            channel: props.get(*pw::keys::AUDIO_CHANNEL).unwrap_or_default().to_owned(),
                        },
                    );
                }
            }
            _ => return,
        }
        self.link_new_ports();
    }

    fn remove_global(&mut self, id: u32) {
        self.app_outputs.remove(&id);
        self.ports.remove(&id);
        self.links.remove(&id);
    }

    fn link_new_ports(&mut self) {
        let Some(our_node) = self.our_node else { return };
        let our_inputs: Vec<(u32, &str)> = self
            .ports
            .iter()
            .filter(|(_, port)| port.node == our_node && !port.is_output)
            .map(|(id, port)| (*id, port.channel.as_str()))
            .collect();
        let mut new_links = Vec::new();
        for (port_id, port) in &self.ports {
            let from_app = self
                .app_outputs
                .get(&port.node)
                .is_some_and(|client| !self.our_clients.contains(client));
            if !port.is_output || !from_app || self.links.contains_key(port_id) {
                continue;
            }
            // Mono apps go to both our channels; stereo ones channel to channel.
            let targets: Vec<u32> = our_inputs
                .iter()
                .filter(|(_, channel)| port.channel == "MONO" || *channel == port.channel)
                .map(|(id, _)| *id)
                .collect();
            if !targets.is_empty() {
                new_links.push((*port_id, port.node, targets));
            }
        }
        for (port_id, node, targets) in new_links {
            let links = targets
                .into_iter()
                .filter_map(|input| self.create_link(node, port_id, our_node, input).ok())
                .collect();
            self.links.insert(port_id, links);
        }
    }

    fn create_link(&self, output_node: u32, output_port: u32, input_node: u32, input_port: u32) -> Result<pw::link::Link> {
        self.core
            .create_object::<pw::link::Link>(
                "link-factory",
                &pw::properties::properties! {
                    *pw::keys::LINK_OUTPUT_NODE => output_node.to_string(),
                    *pw::keys::LINK_OUTPUT_PORT => output_port.to_string(),
                    *pw::keys::LINK_INPUT_NODE => input_node.to_string(),
                    *pw::keys::LINK_INPUT_PORT => input_port.to_string(),
                    // Links die with our connection, so nothing is left behind after a crash.
                    *pw::keys::OBJECT_LINGER => "false",
                },
            )
            .context("linking an app to the audio capture")
    }
}

/// One PipeWire connection with its own loop thread.
struct Session {
    main_loop: pw::main_loop::MainLoopRc,
    core: pw::core::CoreRc,
    ready: SyncSender<Result<()>>,
}

impl Session {
    /// Reports that setup succeeded and runs the loop until the handle is dropped.
    fn run(&self) {
        let _ = self.ready.send(Ok(()));
        self.main_loop.run();
    }
}

/// Runs `body` on a new thread with a fresh PipeWire connection. `body` sets up its streams
/// and calls `Session::run`; setup errors are returned here.
fn spawn<F>(name: &str, body: F) -> Result<AudioHandle>
where
    F: FnOnce(&Session) -> Result<()> + Send + 'static,
{
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            pw::init();
            let connected = (|| -> Result<_> {
                let main_loop = pw::main_loop::MainLoopRc::new(None)?;
                let context = pw::context::ContextRc::new(&main_loop, None)?;
                let core = context.connect_rc(None)?;
                Ok((main_loop, context, core))
            })();
            let (main_loop, _context, core) = match connected {
                Ok(parts) => parts,
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            let quit_loop = main_loop.downgrade();
            let _quit = quit_rx.attach(main_loop.loop_(), move |()| {
                if let Some(main_loop) = quit_loop.upgrade() {
                    main_loop.quit();
                }
            });
            let session = Session {
                main_loop: main_loop.clone(),
                core,
                ready: ready_tx.clone(),
            };
            if let Err(error) = body(&session) {
                let _ = ready_tx.send(Err(error));
            }
        })
        .context("spawning audio thread")?;
    ready_rx.recv().context("audio thread exited during setup")??;
    Ok(AudioHandle { quit: quit_tx })
}
