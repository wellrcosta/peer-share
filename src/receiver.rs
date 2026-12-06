//! Remote shares: one H.264 decoder per sharing peer; newest frame goes to the UI.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant};

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use crate::room::{DecodedFrame, ReceiveStats, Shared};
use crate::signaling::PeerId;

/// Encoded frames waiting for the decoder, across all peers (about half a second at 60 fps).
/// Past this the network drops video until the next keyframe, so memory stays bounded.
pub const QUEUE_FRAMES: usize = 30;

pub enum ReceiverMsg {
    Video(PeerId, Arc<[u8]>),
    /// Peer left or stopped sharing: free its decoder.
    Gone(PeerId),
}

pub fn start(messages: Receiver<ReceiverMsg>, shared: Arc<Shared>) {
    thread::Builder::new()
        .name("decoder".into())
        .spawn(move || run(messages, &shared))
        .expect("failed to spawn decoder thread");
}

const STATS_WINDOW: Duration = Duration::from_secs(1);

/// Frames and bytes from one peer since `since`.
struct Counter {
    since: Instant,
    frames: u32,
    bytes: usize,
}

impl Counter {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            bytes: 0,
        }
    }

    /// Counts one packet; returns the rates once a full window has passed.
    fn record(&mut self, bytes: usize, decoded: bool) -> Option<ReceiveStats> {
        self.bytes += bytes;
        self.frames += u32::from(decoded);
        let elapsed = self.since.elapsed();
        if elapsed < STATS_WINDOW {
            return None;
        }
        let seconds = elapsed.as_secs_f32();
        let stats = ReceiveStats {
            fps: self.frames as f32 / seconds,
            kbps: self.bytes as f32 * 8.0 / 1000.0 / seconds,
        };
        *self = Counter::new();
        Some(stats)
    }
}

fn run(messages: Receiver<ReceiverMsg>, shared: &Shared) {
    let mut decoders: HashMap<PeerId, Decoder> = HashMap::new();
    let mut counters: HashMap<PeerId, Counter> = HashMap::new();
    while let Ok(first) = messages.recv() {
        // Everything queued so far. When behind, every frame is still decoded (later ones
        // depend on it), but only the newest one per peer is converted for display.
        let batch: Vec<ReceiverMsg> = std::iter::once(first).chain(messages.try_iter()).collect();
        let newest = newest_video_per_peer(&batch);
        for (index, message) in batch.into_iter().enumerate() {
            match message {
                ReceiverMsg::Gone(peer) => {
                    decoders.remove(&peer);
                    counters.remove(&peer);
                }
                ReceiverMsg::Video(peer, packet) => {
                    let show = newest.get(&peer) == Some(&index);
                    let (decoded, frame) = decode(&mut decoders, &peer, &packet, show);
                    let stats = counters.entry(peer.clone()).or_insert_with(Counter::new).record(packet.len(), decoded);
                    publish(shared, &peer, frame, stats);
                }
            }
        }
    }
}

/// Index in `batch` of each peer's last video packet.
fn newest_video_per_peer(batch: &[ReceiverMsg]) -> HashMap<PeerId, usize> {
    let mut newest = HashMap::new();
    for (index, message) in batch.iter().enumerate() {
        if let ReceiverMsg::Video(peer, _) = message {
            newest.insert(peer.clone(), index);
        }
    }
    newest
}

fn publish(shared: &Shared, peer: &PeerId, frame: Option<DecodedFrame>, stats: Option<ReceiveStats>) {
    if frame.is_none() && stats.is_none() {
        return;
    }
    shared.update(|view| {
        let Some(peer_view) = view.peers.get_mut(peer) else { return };
        if let Some(frame) = frame {
            peer_view.frame = Some(frame);
        }
        if let Some(stats) = stats {
            peer_view.receive = stats;
        }
    });
}

/// Returns whether a picture was decoded, and its RGBA copy when `show`.
/// Decode errors are expected until the first keyframe arrives; they are not fatal.
fn decode(decoders: &mut HashMap<PeerId, Decoder>, peer: &PeerId, packet: &[u8], show: bool) -> (bool, Option<DecodedFrame>) {
    if !decoders.contains_key(peer) {
        let Ok(decoder) = Decoder::new() else { return (false, None) };
        decoders.insert(peer.clone(), decoder);
    }
    let Some(decoder) = decoders.get_mut(peer) else { return (false, None) };
    let Ok(Some(yuv)) = decoder.decode(packet) else { return (false, None) };
    if !show {
        return (true, None);
    }
    let (width, height) = yuv.dimensions();
    let mut rgba = vec![0; width * height * 4];
    yuv.write_rgba8(&mut rgba);
    (true, Some(DecodedFrame { width, height, rgba }))
}
