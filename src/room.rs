//! A joined room: wires together networking, the local share and remote decoding,
//! and holds the state the UI renders.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use eframe::egui;

use crate::audio::{self, AudioChunk, AudioHandle, Mixer};
use crate::net::{self, NetCommand, NetHandle};
use crate::receiver;
use crate::sender::{self, Quality, SendStats, Share};
use crate::signaling::PeerId;

pub struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

pub struct PeerView {
    pub nick: String,
    pub sharing: bool,
    pub connected: bool,
    /// When the current connection attempt started (or the last connection dropped).
    pub connecting_since: std::time::Instant,
    /// Newest decoded frame not yet uploaded to the GPU by the UI.
    pub frame: Option<DecodedFrame>,
}

#[derive(Default)]
pub struct RoomView {
    pub status: String,
    /// How reachable this computer is (NAT type, IPv6), for debugging connections.
    pub network: String,
    pub peers: BTreeMap<PeerId, PeerView>,
    pub sharing: bool,
    pub send_stats: SendStats,
    /// Small copy of what we are sending, while the preview is on.
    pub self_preview: Option<DecodedFrame>,
}

pub struct Shared {
    pub ctx: egui::Context,
    pub view: Mutex<RoomView>,
    pub quality: Mutex<Quality>,
    /// Set when a viewer needs a keyframe (new viewer, packet loss); the encoder clears it.
    pub keyframe_wanted: AtomicBool,
    /// Set by the UI when the local preview is shown; the encoder then also makes thumbnails.
    pub preview_wanted: AtomicBool,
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
    pub shared: Arc<Shared>,
    net: NetHandle,
    share: Option<Share>,
    pub mixer: Arc<Mixer>,
    /// Feeds the audio encoder; capture streams get clones.
    audio_in: mpsc::Sender<AudioChunk>,
    _playback: Option<AudioHandle>,
    mic: Option<AudioHandle>,
    system_audio: Option<AudioHandle>,
    /// Whether to send computer sound along with the screen.
    share_audio: bool,
}

impl Room {
    pub fn join(ctx: egui::Context, name: String, nick: String, quality: Quality) -> Room {
        let shared = Arc::new(Shared {
            ctx,
            view: Mutex::new(RoomView {
                status: "Connecting to room…".into(),
                ..Default::default()
            }),
            quality: Mutex::new(quality),
            keyframe_wanted: AtomicBool::new(false),
            preview_wanted: AtomicBool::new(false),
        });
        let (video_tx, video_rx) = mpsc::channel();
        receiver::start(video_rx, shared.clone());
        let mixer = Arc::new(Mixer::default());
        let audio_tx = audio::start_decoder(mixer.clone());
        let net = net::start(name.clone(), nick, shared.clone(), video_tx, audio_tx);
        let audio_in = audio::start_encoder(net.clone());
        let playback = audio::start_playback(mixer.clone())
            .inspect_err(|error| shared.update(|view| view.status = format!("No audio output: {error:#}")))
            .ok();
        Room {
            name,
            shared,
            net,
            share: None,
            mixer,
            audio_in,
            _playback: playback,
            mic: None,
            system_audio: None,
            share_audio: true,
        }
    }

    pub fn set_quality(&self, quality: Quality) {
        *self.shared.quality.lock().unwrap() = quality;
    }

    pub fn set_preview(&self, enabled: bool) {
        self.shared.preview_wanted.store(enabled, Ordering::Relaxed);
    }

    pub fn start_share(&mut self) {
        self.shared.update(|view| view.sharing = true);
        self.net.send(NetCommand::SetSharing(true));
        self.share = Some(sender::Share::start(self.shared.clone(), self.net.clone()));
    }

    pub fn mic_on(&self) -> bool {
        self.mic.is_some()
    }

    pub fn set_mic(&mut self, on: bool) {
        self.mic = None;
        if on {
            self.mic = audio::start_mic(self.audio_in.clone())
                .inspect_err(|error| self.shared.update(|view| view.status = format!("Microphone: {error:#}")))
                .ok();
        }
    }

    pub fn share_audio(&self) -> bool {
        self.share_audio
    }

    pub fn set_share_audio(&mut self, on: bool) {
        self.share_audio = on;
    }

    /// Runs the computer sound capture exactly while sharing with audio on. Called every UI frame,
    /// because sharing can also end on its own (picker cancelled, window closed).
    pub fn sync_system_audio(&mut self) {
        let wanted = self.share_audio && self.shared.view.lock().unwrap().sharing;
        if wanted == self.system_audio.is_some() {
            return;
        }
        self.system_audio = None;
        if wanted {
            match audio::start_system_audio(self.audio_in.clone()) {
                Ok(handle) => self.system_audio = Some(handle),
                Err(error) => {
                    self.share_audio = false; // don't retry every frame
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
        self.share = None;
        self.mic = None;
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

    /// Two rooms in one process, over the real public relays and real UDP: needs internet.
    #[test]
    #[ignore = "needs internet access to Nostr relays and STUN"]
    fn two_peers_connect_and_stream_video() {
        let name = format!("e2e-{}", std::process::id());
        let alice = Room::join(egui::Context::default(), name.clone(), "alice".into(), Quality::Text720);
        let bob = Room::join(egui::Context::default(), name, "bob".into(), Quality::Text720);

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

        // Voice: a second of tone through the real encoder thread reaches bob's mixer.
        let alice_id = bob.shared.view.lock().unwrap().peers.iter().find(|(_, p)| p.nick == "alice").map(|(id, _)| id.clone()).unwrap();
        let tone: Vec<f32> = (0..48_000).map(|i| 0.2 * (i as f32 * 0.0576).sin()).collect();
        alice.audio_in.send(AudioChunk { track: audio::Track::Voice, samples: tone }).unwrap();
        wait_for("bob to receive alice's voice", Duration::from_secs(10), || {
            bob.mixer.has_track(&alice_id, audio::Track::Voice)
        });

        // Video goes peer to peer and can beat the relayed "sharing" announcement.
        wait_for("bob to see alice sharing", Duration::from_secs(10), || {
            bob.shared.view.lock().unwrap().peers.values().any(|p| p.nick == "alice" && p.sharing)
        });

        drop(alice);
        wait_for("bob to see alice leave", Duration::from_secs(15), || {
            !bob.shared.view.lock().unwrap().peers.values().any(|p| p.nick == "alice")
        });
    }
}
