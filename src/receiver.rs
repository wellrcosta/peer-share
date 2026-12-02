//! Remote shares: one H.264 decoder per sharing peer; newest frame goes to the UI.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::thread;

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use crate::room::{DecodedFrame, Shared};
use crate::signaling::PeerId;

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

fn run(messages: Receiver<ReceiverMsg>, shared: &Shared) {
    let mut decoders: HashMap<PeerId, Decoder> = HashMap::new();
    for message in messages {
        match message {
            ReceiverMsg::Gone(peer) => {
                decoders.remove(&peer);
            }
            ReceiverMsg::Video(peer, packet) => {
                let Some(frame) = decode(&mut decoders, &peer, &packet) else { continue };
                shared.update(|view| {
                    if let Some(peer_view) = view.peers.get_mut(&peer) {
                        peer_view.frame = Some(frame);
                    }
                });
            }
        }
    }
}

/// Decode errors are expected until the first keyframe arrives; they are not fatal.
fn decode(decoders: &mut HashMap<PeerId, Decoder>, peer: &PeerId, packet: &[u8]) -> Option<DecodedFrame> {
    if !decoders.contains_key(peer) {
        decoders.insert(peer.clone(), Decoder::new().ok()?);
    }
    let decoder = decoders.get_mut(peer)?;
    let yuv = decoder.decode(packet).ok()??;
    let (width, height) = yuv.dimensions();
    let mut rgba = vec![0; width * height * 4];
    yuv.write_rgba8(&mut rgba);
    Some(DecodedFrame { width, height, rgba })
}
