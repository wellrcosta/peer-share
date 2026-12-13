//! A joined room: wires together networking, the local share and remote decoding,
//! and holds the state the UI renders.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, mpsc};

use eframe::egui;

use crate::adaptive::Adapter;
use crate::audio::{self, AudioHandle, Mixer};
use crate::capture::Source;
use crate::crash;
use crate::net::{self, NetCommand, NetHandle};
use crate::receiver;
use crate::sender::{self, Quality, SendStats, Share};
use crate::signaling::PeerId;

pub struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// How well this computer can be reached over IPv4, from STUN.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Good,
    Limited,
    LanOnly,
}

#[derive(Clone, Copy)]
pub struct NetworkStatus {
    pub ipv4: Reach,
    /// Why, in a few words, for the tooltip.
    pub ipv4_detail: &'static str,
    pub ipv6: bool,
}

/// Connection quality to one peer, refreshed about once a second.
#[derive(Clone, Copy, Default)]
pub struct LinkStats {
    pub rtt: Option<std::time::Duration>,
    pub jitter_ms: Option<f32>,
    /// 0.0..=1.0 of incoming packets lost.
    pub loss: Option<f32>,
    pub ipv6: Option<bool>,
}

/// What arrives from one sharing peer, measured over the last second.
#[derive(Clone, Copy, Default)]
pub struct ReceiveStats {
    pub fps: f32,
    pub kbps: f32,
}

pub struct PeerView {
    pub nick: String,
    pub sharing: bool,
    pub connected: bool,
    /// When the current connection attempt started (or the last connection dropped).
    pub connecting_since: std::time::Instant,
    /// Newest decoded frame not yet uploaded to the GPU by the UI.
    pub frame: Option<DecodedFrame>,
    pub link: LinkStats,
    pub receive: ReceiveStats,
}

#[derive(Default)]
pub struct RoomView {
    pub status: String,
    /// How reachable this computer is, once known.
    pub network: Option<NetworkStatus>,
    pub peers: BTreeMap<PeerId, PeerView>,
    pub sharing: bool,
    pub send_stats: SendStats,
    pub receiving_peers: usize,
    /// Small copy of what we are sending, while the preview is on.
    pub self_preview: Option<DecodedFrame>,
}

pub struct Shared {
    pub ctx: egui::Context,
    pub view: Mutex<RoomView>,
    /// What the encoders use: the user's pick, or lower while `adapter` says so.
    pub quality: Mutex<Quality>,
    pub adapter: Mutex<Adapter>,
    /// Worst packet loss reported by the viewers of our share, 0.0..=1.0.
    pub viewer_loss: Mutex<f32>,
    /// Set when a viewer needs a keyframe (new viewer, packet loss); the encoder clears it.
    pub keyframe_wanted: AtomicBool,
}

impl Shared {
    /// Mutates the view and wakes the UI.
    pub fn update<R>(&self, change: impl FnOnce(&mut RoomView) -> R) -> R {
        let result = change(&mut self.view.lock().unwrap());
        self.ctx.request_repaint();
        result
    }
}

pub struct Room {
    pub name: String,
    /// Empty for an open room.
    pub password: String,
    /// What the local share shows, when picked from our own list (Windows).
    pub share_label: Option<String>,
    pub shared: Arc<Shared>,
    net: NetHandle,
    share: Option<Share>,
    pub mixer: Arc<Mixer>,
    /// Feeds the audio encoder; capture streams get clones.
    audio_in: mpsc::Sender<Vec<f32>>,
    _playback: Option<AudioHandle>,
    system_audio: Option<AudioHandle>,
    /// Whether to send computer sound along with the screen.
    share_audio: bool,
    /// The app whose sound is shared, when sharing one window; None shares all other apps.
    shared_process: Option<u32>,
    /// The share is the camera, not a screen.
    camera: bool,
    nick: String,
    /// Sharing state last handed to the crash handler, to notice when sharing ends on its own.
    remembered_sharing: bool,
}

impl Room {
    pub fn join(ctx: egui::Context, name: String, password: String, nick: String, quality: Quality) -> Room {
        let shared = Arc::new(Shared {
            ctx,
            view: Mutex::new(RoomView {
                status: "Connecting to room…".into(),
                ..Default::default()
            }),
            quality: Mutex::new(quality),
            adapter: Mutex::new(Adapter::new(quality)),
            viewer_loss: Mutex::new(0.0),
            keyframe_wanted: AtomicBool::new(false),
        });
        let (video_tx, video_rx) = mpsc::sync_channel(receiver::QUEUE_FRAMES);
        receiver::start(video_rx, shared.clone());
        let mixer = Arc::new(Mixer::default());
        let audio_tx = audio::start_decoder(mixer.clone());
        let net = net::start(name.clone(), password.clone(), nick.clone(), shared.clone(), video_tx, audio_tx);
        let audio_in = audio::start_encoder(net.clone());
        let playback = audio::start_playback(mixer.clone())
            .inspect_err(|error| shared.update(|view| view.status = format!("No audio output: {error:#}")))
            .ok();
        let room = Room {
            name,
            password,
            share_label: None,
            shared,
            net,
            share: None,
            mixer,
            audio_in,
            _playback: playback,
            system_audio: None,
            share_audio: true,
            shared_process: None,
            camera: false,
            nick,
            remembered_sharing: false,
        };
        room.remember_for_restart();
        room
    }

    /// The user's pick: the new ceiling for automatic quality, which starts over from it.
    pub fn set_quality(&self, quality: Quality) {
        *self.shared.adapter.lock().unwrap() = Adapter::new(quality);
        *self.shared.quality.lock().unwrap() = quality;
        self.remember_for_restart();
    }

    /// Called on every change that a restart after a GPU crash should bring back.
    fn remember_for_restart(&self) {
        let sharing = self.shared.view.lock().unwrap().sharing;
        crash::set_current_room(Some(crash::Rejoin {
            room: self.name.clone(),
            password: self.password.clone(),
            nick: self.nick.clone(),
            quality: self.shared.adapter.lock().unwrap().ceiling(),
            share_audio: self.share_audio,
            sharing: sharing.then(|| crash::SharedSource {
                label: self.share_label.clone(),
                process_id: self.shared_process,
                camera: self.camera,
            }),
        }));
    }

    /// `source` is None where the system shows its own picker (Linux).
    pub fn start_share(&mut self, source: Option<Source>) {
        self.shared_process = source.as_ref().and_then(|source| source.process_id);
        self.share_label = source.as_ref().map(|source| source.label.clone());
        self.camera = false;
        self.prepare_share();
        self.share = Some(sender::Share::start(self.shared.clone(), self.net.clone(), source));
        self.remember_for_restart();
    }

    /// Shares the default camera instead of a screen.
    pub fn start_camera(&mut self) {
        self.shared_process = None;
        self.share_label = Some("Camera".into());
        self.camera = true;
        self.prepare_share();
        self.share = Some(sender::Share::start_camera(self.shared.clone(), self.net.clone()));
        self.remember_for_restart();
    }

    fn prepare_share(&mut self) {
        self.system_audio = None; // restarted for the new source by sync_system_audio
        // Each share starts from the user's pick again.
        let ceiling = self.shared.adapter.lock().unwrap().ceiling();
        *self.shared.adapter.lock().unwrap() = Adapter::new(ceiling);
        *self.shared.quality.lock().unwrap() = ceiling;
        *self.shared.viewer_loss.lock().unwrap() = 0.0; // reports from an earlier share are stale
        self.shared.update(|view| view.sharing = true);
        self.net.send(NetCommand::SetSharing(true));
        self.remembered_sharing = true;
    }

    pub fn share_audio(&self) -> bool {
        self.share_audio
    }

    pub fn set_share_audio(&mut self, on: bool) {
        self.share_audio = on;
        self.remember_for_restart();
    }

    /// Runs the computer sound capture exactly while sharing with audio on. Called every UI frame,
    /// because sharing can also end on its own (picker cancelled, window closed).
    pub fn sync_system_audio(&mut self) {
        let sharing = self.shared.view.lock().unwrap().sharing;
        // Sharing also ends from the capture side (stop button, closed window, cancelled picker).
        if sharing != self.remembered_sharing {
            self.remembered_sharing = sharing;
            self.remember_for_restart();
        }
        let wanted = self.share_audio && sharing;
        if wanted == self.system_audio.is_some() {
            return;
        }
        self.system_audio = None;
        if wanted {
            match audio::start_system_audio(self.audio_in.clone(), self.shared_process) {
                Ok(handle) => self.system_audio = Some(handle),
                Err(error) => {
                    self.share_audio = false; // don't retry every frame
                    self.remember_for_restart();
                    self.shared.update(|view| view.status = format!("Computer sound: {error:#}"));
                }
            }
        }
    }

    /// Dropping the share stops capture; the encoder thread then reports sharing = false.
    pub fn stop_share(&mut self) {
        self.share = None;
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        crash::set_current_room(None);
        self.share = None;
        self.system_audio = None;
        self.net.send(NetCommand::Leave);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use openh264::encoder::Encoder;
    use openh264::formats::{BgraSliceU8, YUVBuffer};

    use super::*;

    fn wait_for(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < timeout, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Two rooms in one process, over the real signaling server and real UDP: needs internet.
    #[test]
    #[ignore = "needs internet access to the signaling server and STUN"]
    fn two_peers_connect_and_stream_video() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let name = format!("e2e-{}", std::process::id());
        let alice = Room::join(egui::Context::default(), name.clone(), String::new(), "alice".into(), Quality::Text720);
        let bob = Room::join(egui::Context::default(), name, String::new(), "bob".into(), Quality::Text720);

        let connected = |room: &Room, nick: &str| {
            let view = room.shared.view.lock().unwrap();
            view.peers.values().any(|peer| peer.nick == nick && peer.connected)
        };
        wait_for("peers to connect", Duration::from_secs(45), || {
            connected(&alice, "bob") && connected(&bob, "alice")
        });

        alice.net.send(NetCommand::SetSharing(true));
        let (width, height) = (640, 360);
        let mut encoder = Encoder::new().unwrap();
        let mut yuv = YUVBuffer::new(width, height);
        let mut pixels = vec![0u8; width * height * 4];

        let start = Instant::now();
        let received = loop {
            assert!(start.elapsed() < Duration::from_secs(20), "bob never decoded a frame");
            let shade = (start.elapsed().as_millis() / 10 % 255) as u8;
            pixels.iter_mut().for_each(|p| *p = shade);
            yuv.read_bgra8(BgraSliceU8::new(&pixels, (width, height)));
            let packet = encoder.encode(&yuv).unwrap().to_vec();
            alice.net.send(NetCommand::Video(packet.into()));
            std::thread::sleep(Duration::from_millis(33));

            let mut view = bob.shared.view.lock().unwrap();
            if let Some(frame) = view.peers.values_mut().find(|p| p.nick == "alice").and_then(|p| p.frame.take()) {
                break frame;
            }
        };
        assert_eq!((received.width, received.height), (width, height));
        wait_for("alice to confirm one viewer", Duration::from_secs(10), || {
            alice.shared.view.lock().unwrap().receiving_peers == 1
        });

        // Sound: a second of stereo tone through the real encoder thread reaches bob's mixer.
        let alice_id = bob.shared.view.lock().unwrap().peers.iter().find(|(_, p)| p.nick == "alice").map(|(id, _)| id.clone()).unwrap();
        let tone: Vec<f32> = (0..2 * 48_000).map(|i| 0.2 * ((i / 2) as f32 * 0.0576).sin()).collect();
        alice.audio_in.send(tone).unwrap();
        wait_for("bob to receive alice's sound", Duration::from_secs(10), || bob.mixer.has_track(&alice_id));

        // Video goes peer to peer and can beat the relayed "sharing" announcement.
        wait_for("bob to see alice sharing", Duration::from_secs(10), || {
            bob.shared.view.lock().unwrap().peers.values().any(|p| p.nick == "alice" && p.sharing)
        });

        alice.net.send(NetCommand::SetSharing(false));
        wait_for("alice to clear the viewer count", Duration::from_secs(10), || {
            alice.shared.view.lock().unwrap().receiving_peers == 0
        });

        drop(alice);
        wait_for("bob to see alice leave", Duration::from_secs(15), || {
            !bob.shared.view.lock().unwrap().peers.values().any(|p| p.nick == "alice")
        });
    }
}
