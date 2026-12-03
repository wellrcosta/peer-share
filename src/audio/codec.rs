//! Opus encoding of local computer sound and decoding of remote sound, each on its own thread.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use opus::{Application, Bitrate, Channels, Decoder, Encoder};

use super::{CHANNELS, FRAME_SAMPLES, Mixer, SAMPLE_RATE};
use crate::net::{NetCommand, NetHandle};
use crate::signaling::PeerId;

const BITRATE: i32 = 96_000;
/// Opus never needs more for one 20 ms frame at these bitrates.
const MAX_PACKET: usize = 4000;

/// Starts the encoder thread, fed interleaved stereo chunks. It stops once every returned
/// sender (and its clones) is dropped.
pub fn start_encoder(net: NetHandle) -> Sender<Vec<f32>> {
    let (chunks_tx, chunks_rx) = mpsc::channel::<Vec<f32>>();
    thread::Builder::new()
        .name("audio-encoder".into())
        .spawn(move || {
            if let Err(error) = run_encoder(chunks_rx, &net) {
                eprintln!("[audio] encoder stopped: {error}");
            }
        })
        .expect("failed to spawn audio encoder thread");
    chunks_tx
}

fn run_encoder(chunks: Receiver<Vec<f32>>, net: &NetHandle) -> Result<(), opus::Error> {
    let mut opus = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio)?;
    opus.set_bitrate(Bitrate::Bits(BITRATE))?;
    // Lets the receiver rebuild a lost packet from the next one.
    opus.set_inband_fec(true)?;
    opus.set_packet_loss_perc(5)?;
    let frame_len = FRAME_SAMPLES * CHANNELS;
    let mut pending = Vec::new();
    let mut packet = vec![0; MAX_PACKET];
    for chunk in chunks {
        pending.extend_from_slice(&chunk);
        while pending.len() >= frame_len {
            let len = opus.encode_float(&pending[..frame_len], &mut packet)?;
            pending.drain(..frame_len);
            net.send(NetCommand::Audio(packet[..len].into()));
        }
    }
    Ok(())
}

pub enum AudioMsg {
    Packet(PeerId, Arc<[u8]>),
    /// Peer left: free its decoders and buffers.
    Gone(PeerId),
}

/// Starts the decoder thread; it stops when every sender is dropped.
pub fn start_decoder(mixer: Arc<Mixer>) -> Sender<AudioMsg> {
    let (messages_tx, messages_rx) = mpsc::channel::<AudioMsg>();
    thread::Builder::new()
        .name("audio-decoder".into())
        .spawn(move || run_decoder(messages_rx, &mixer))
        .expect("failed to spawn audio decoder thread");
    messages_tx
}

fn run_decoder(messages: Receiver<AudioMsg>, mixer: &Mixer) {
    let mut decoders: HashMap<PeerId, Decoder> = HashMap::new();
    let mut pcm = vec![0.0f32; FRAME_SAMPLES * CHANNELS * 6]; // room for the longest Opus frame (120 ms)
    for message in messages {
        match message {
            AudioMsg::Gone(peer) => {
                decoders.remove(&peer);
                mixer.remove_peer(&peer);
            }
            AudioMsg::Packet(peer, packet) => {
                if !decoders.contains_key(&peer) {
                    let Ok(decoder) = Decoder::new(SAMPLE_RATE, Channels::Stereo) else { continue };
                    decoders.insert(peer.clone(), decoder);
                }
                let decoder = decoders.get_mut(&peer).expect("inserted above");
                // A corrupt packet only costs its own 20 ms.
                let Ok(frames) = decoder.decode_float(&packet, &mut pcm, false) else { continue };
                mixer.push(&peer, &pcm[..frames * CHANNELS]);
            }
        }
    }
}
