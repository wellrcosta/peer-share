//! Opus encoding of local audio and decoding of remote audio, each on its own thread.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use nnnoiseless::DenoiseState;
use opus::{Application, Bitrate, Channels, Decoder, Encoder};

use super::{AudioChunk, FRAME_SAMPLES, Mixer, SAMPLE_RATE, Track, mono_to_stereo};
use crate::net::{NetCommand, NetHandle};
use crate::signaling::PeerId;

const VOICE_BITRATE: i32 = 32_000;
const SCREEN_AUDIO_BITRATE: i32 = 96_000;
/// Opus never needs more for one 20 ms frame at these bitrates.
const MAX_PACKET: usize = 4000;
/// RNNoise works on 16-bit sample values, not -1.0..1.0.
const I16_SCALE: f32 = 32_768.0;

/// Starts the encoder thread. It stops once every returned sender (and its clones) is dropped.
pub fn start_encoder(net: NetHandle) -> Sender<AudioChunk> {
    let (chunks_tx, chunks_rx) = mpsc::channel::<AudioChunk>();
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

fn run_encoder(chunks: Receiver<AudioChunk>, net: &NetHandle) -> Result<(), opus::Error> {
    let mut voice = TrackEncoder::new(Track::Voice)?;
    let mut screen = TrackEncoder::new(Track::ScreenAudio)?;
    let mut denoiser = Denoiser::new();
    for chunk in chunks {
        match chunk.track {
            Track::Voice => voice.push(&denoiser.process(&chunk.samples), net)?,
            Track::ScreenAudio => screen.push(&chunk.samples, net)?,
        }
    }
    Ok(())
}

struct TrackEncoder {
    track: Track,
    opus: Encoder,
    pending: Vec<f32>,
    packet: Vec<u8>,
}

impl TrackEncoder {
    fn new(track: Track) -> Result<Self, opus::Error> {
        let (channels, application, bitrate) = match track {
            Track::Voice => (Channels::Mono, Application::Voip, VOICE_BITRATE),
            Track::ScreenAudio => (Channels::Stereo, Application::Audio, SCREEN_AUDIO_BITRATE),
        };
        let mut opus = Encoder::new(SAMPLE_RATE, channels, application)?;
        opus.set_bitrate(Bitrate::Bits(bitrate))?;
        // Lets the receiver rebuild a lost packet from the next one.
        opus.set_inband_fec(true)?;
        opus.set_packet_loss_perc(5)?;
        Ok(Self {
            track,
            opus,
            pending: Vec::new(),
            packet: vec![0; MAX_PACKET],
        })
    }

    fn push(&mut self, samples: &[f32], net: &NetHandle) -> Result<(), opus::Error> {
        self.pending.extend_from_slice(samples);
        let frame_len = FRAME_SAMPLES * self.track.channels();
        while self.pending.len() >= frame_len {
            let len = self.opus.encode_float(&self.pending[..frame_len], &mut self.packet)?;
            self.pending.drain(..frame_len);
            net.send(NetCommand::Audio(self.track, self.packet[..len].into()));
        }
        Ok(())
    }
}

/// RNNoise on the microphone: removes fans, keyboards and other steady noise.
struct Denoiser {
    state: Box<DenoiseState<'static>>,
    pending: Vec<f32>,
    output: Vec<f32>,
}

impl Denoiser {
    fn new() -> Self {
        Self {
            state: DenoiseState::new(),
            pending: Vec::new(),
            output: vec![0.0; DenoiseState::FRAME_SIZE],
        }
    }

    /// Returns the denoised samples available so far (RNNoise works in 10 ms blocks).
    fn process(&mut self, samples: &[f32]) -> Vec<f32> {
        self.pending.extend(samples.iter().map(|sample| sample * I16_SCALE));
        let mut clean = Vec::with_capacity(self.pending.len());
        let mut blocks = self.pending.chunks_exact(DenoiseState::FRAME_SIZE);
        for block in &mut blocks {
            self.state.process_frame(&mut self.output, block);
            clean.extend(self.output.iter().map(|sample| sample / I16_SCALE));
        }
        let leftover = blocks.remainder().len();
        self.pending.drain(..self.pending.len() - leftover);
        clean
    }
}

pub enum AudioMsg {
    Packet(PeerId, Track, Arc<[u8]>),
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
    let mut decoders: HashMap<(PeerId, Track), Decoder> = HashMap::new();
    let mut pcm = vec![0.0f32; FRAME_SAMPLES * 2 * 6]; // room for the longest Opus frame (120 ms)
    for message in messages {
        match message {
            AudioMsg::Gone(peer) => {
                decoders.retain(|(id, _), _| *id != peer);
                mixer.remove_peer(&peer);
            }
            AudioMsg::Packet(peer, track, packet) => {
                let key = (peer, track);
                if !decoders.contains_key(&key) {
                    let channels = if track.channels() == 1 { Channels::Mono } else { Channels::Stereo };
                    let Ok(decoder) = Decoder::new(SAMPLE_RATE, channels) else { continue };
                    decoders.insert(key.clone(), decoder);
                }
                let decoder = decoders.get_mut(&key).expect("inserted above");
                // A corrupt packet only costs its own 20 ms.
                let Ok(frames) = decoder.decode_float(&packet, &mut pcm, false) else { continue };
                let samples = &pcm[..frames * track.channels()];
                match track {
                    Track::Voice => mixer.push(&key.0, track, &mono_to_stereo(samples)),
                    Track::ScreenAudio => mixer.push(&key.0, track, samples),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denoiser_keeps_sample_count_across_odd_chunks() {
        let mut denoiser = Denoiser::new();
        let produced: usize = [300, 700, 960, 1].iter().map(|&n| denoiser.process(&vec![0.0; n]).len()).sum();
        let total = 300 + 700 + 960 + 1;
        assert_eq!(produced, total - total % DenoiseState::FRAME_SIZE);
    }
}
