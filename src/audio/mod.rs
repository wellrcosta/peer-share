//! Audio: microphone voice and shared computer sound, Opus over the same peer connections as video.
//!
//! Everything runs at 48 kHz. Voice is mono, screen audio is stereo; the mixer always outputs stereo.

mod codec;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

pub use codec::{AudioMsg, start_decoder, start_encoder};
#[cfg(target_os = "linux")]
pub use linux::{AudioHandle, start_mic, start_playback, start_system_audio};
#[cfg(windows)]
pub use windows::{AudioHandle, start_mic, start_playback, start_system_audio};

use crate::signaling::PeerId;

pub const SAMPLE_RATE: u32 = 48_000;
/// 20 ms, the usual Opus frame for real-time audio.
pub const FRAME_SAMPLES: usize = 960;
/// Audio is held back this long before playing, to absorb network jitter.
const PREBUFFER_FRAMES: usize = SAMPLE_RATE as usize * 60 / 1000;
/// Beyond this much queued audio we skip ahead, so latency cannot grow without bound.
const MAX_BUFFER_FRAMES: usize = SAMPLE_RATE as usize * 200 / 1000;

/// The two audio tracks each person can send.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Track {
    Voice,
    ScreenAudio,
}

impl Track {
    pub fn channels(self) -> usize {
        match self {
            Track::Voice => 1,
            Track::ScreenAudio => 2,
        }
    }
}

/// Raw 48 kHz samples from a local source, interleaved by `track.channels()`.
pub struct AudioChunk {
    pub track: Track,
    pub samples: Vec<f32>,
}

/// What the local user chose to hear from one person.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeerAudio {
    pub voice_muted: bool,
    pub screen_muted: bool,
    /// 1.0 is unchanged.
    pub volume: f32,
}

impl Default for PeerAudio {
    fn default() -> Self {
        Self {
            voice_muted: false,
            screen_muted: false,
            volume: 1.0,
        }
    }
}

#[derive(Default)]
struct TrackBuffer {
    /// Interleaved stereo.
    samples: VecDeque<f32>,
    /// False until the prebuffer fills, and again after running dry.
    playing: bool,
}

/// Jitter buffers for every remote track, mixed into one stereo output.
#[derive(Default)]
pub struct Mixer {
    state: Mutex<MixerState>,
}

#[derive(Default)]
struct MixerState {
    tracks: HashMap<(PeerId, Track), TrackBuffer>,
    settings: HashMap<PeerId, PeerAudio>,
}

impl Mixer {
    /// Queues decoded stereo samples from one remote track.
    pub fn push(&self, peer: &PeerId, track: Track, stereo: &[f32]) {
        let mut state = self.state.lock().unwrap();
        let buffer = state.tracks.entry((peer.clone(), track)).or_default();
        buffer.samples.extend(stereo);
        let queued_frames = buffer.samples.len() / 2;
        if queued_frames > MAX_BUFFER_FRAMES {
            let excess = (queued_frames - PREBUFFER_FRAMES) * 2;
            buffer.samples.drain(..excess);
        }
    }

    #[cfg(test)]
    pub fn has_track(&self, peer: &PeerId, track: Track) -> bool {
        self.state.lock().unwrap().tracks.contains_key(&(peer.clone(), track))
    }

    pub fn remove_peer(&self, peer: &PeerId) {
        self.state.lock().unwrap().tracks.retain(|(id, _), _| id != peer);
    }

    pub fn settings(&self, peer: &PeerId) -> PeerAudio {
        self.state.lock().unwrap().settings.get(peer).copied().unwrap_or_default()
    }

    pub fn set_settings(&self, peer: &PeerId, settings: PeerAudio) {
        self.state.lock().unwrap().settings.insert(peer.clone(), settings);
    }

    /// Fills `out` (interleaved stereo) with the mix of every track ready to play.
    // ponytail: one lock per audio callback; per-track lock-free queues if it ever glitches.
    pub fn mix_into(&self, out: &mut [f32]) {
        out.fill(0.0);
        let mut guard = self.state.lock().unwrap();
        let MixerState { tracks, settings } = &mut *guard;
        for ((peer, track), buffer) in tracks.iter_mut() {
            let gain = gain_for(settings.get(peer).copied().unwrap_or_default(), *track);
            mix_track(buffer, gain, out);
        }
        for sample in out.iter_mut() {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }
}

fn gain_for(settings: PeerAudio, track: Track) -> f32 {
    let muted = match track {
        Track::Voice => settings.voice_muted,
        Track::ScreenAudio => settings.screen_muted,
    };
    if muted { 0.0 } else { settings.volume }
}

/// Drains up to `out.len()` samples of one track into `out`. Muted tracks are drained too,
/// so unmuting resumes live instead of replaying old audio.
fn mix_track(buffer: &mut TrackBuffer, gain: f32, out: &mut [f32]) {
    if !buffer.playing {
        if buffer.samples.len() / 2 < PREBUFFER_FRAMES {
            return;
        }
        buffer.playing = true;
    }
    let available = buffer.samples.len().min(out.len());
    for (target, sample) in out.iter_mut().zip(buffer.samples.drain(..available)) {
        *target += sample * gain;
    }
    if available < out.len() {
        buffer.playing = false; // ran dry: wait for a full prebuffer again
    }
}

/// Turns mono samples into interleaved stereo.
pub fn mono_to_stereo(mono: &[f32]) -> Vec<f32> {
    mono.iter().flat_map(|&sample| [sample, sample]).collect()
}

/// Linear interpolation from the device rate to 48 kHz. Plenty for a voice track.
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Position of the next output sample, relative to `previous`.
    position: f64,
    previous: f32,
}

#[cfg_attr(not(windows), allow(dead_code))] // only Windows microphones need it
impl Resampler {
    pub fn new(input_rate: u32) -> Self {
        Self {
            step: f64::from(input_rate) / f64::from(SAMPLE_RATE),
            position: 0.0,
            previous: 0.0,
        }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if (self.step - 1.0).abs() < f64::EPSILON {
            return input.to_vec();
        }
        let mut output = Vec::with_capacity((input.len() as f64 / self.step) as usize + 1);
        // Index 0 is the last sample of the previous call, so output stays continuous.
        let sample_at = |index: usize| if index == 0 { self.previous } else { input[index - 1] };
        while self.position < input.len() as f64 {
            let index = self.position.floor() as usize;
            let fraction = (self.position - index as f64) as f32;
            let (a, b) = (sample_at(index), sample_at(index + 1));
            output.push(a + (b - a) * fraction);
            self.position += self.step;
        }
        self.position -= input.len() as f64;
        if let Some(&last) = input.last() {
            self.previous = last;
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_converts_rate_continuously() {
        let mut resampler = Resampler::new(44_100);
        let output: Vec<f32> = (0..100).flat_map(|_| resampler.process(&[0.5; 441])).collect();
        // One second of 44.1 kHz becomes one second of 48 kHz (give or take a sample).
        assert!((output.len() as i64 - 48_000).abs() <= 1, "{}", output.len());
        // A constant stays constant across chunk boundaries (after the first ramp from 0).
        assert!(output[2..].iter().all(|&s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn mixer_prebuffers_mutes_and_caps_latency() {
        let mixer = Mixer::default();
        let peer: PeerId = "peer".into();
        let mut out = vec![0.0; 2 * FRAME_SAMPLES];

        // Less than the prebuffer: silence.
        mixer.push(&peer, Track::Voice, &vec![0.5; 2 * FRAME_SAMPLES]);
        mixer.mix_into(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));

        // Prebuffer full: plays, scaled by volume.
        mixer.push(&peer, Track::Voice, &vec![0.5; 4 * FRAME_SAMPLES]);
        mixer.set_settings(&peer, PeerAudio { volume: 0.5, ..Default::default() });
        mixer.mix_into(&mut out);
        assert!(out.iter().all(|&s| (s - 0.25).abs() < 1e-6));

        // Voice muted: silent, screen audio still plays.
        mixer.set_settings(&peer, PeerAudio { voice_muted: true, ..Default::default() });
        mixer.push(&peer, Track::ScreenAudio, &vec![0.1; 2 * PREBUFFER_FRAMES]);
        mixer.mix_into(&mut out);
        assert!(out.iter().all(|&s| (s - 0.1).abs() < 1e-6));

        // A burst far beyond the cap is trimmed back to the prebuffer.
        mixer.push(&peer, Track::ScreenAudio, &vec![0.1; 2 * 10 * MAX_BUFFER_FRAMES]);
        let state = mixer.state.lock().unwrap();
        assert_eq!(state.tracks[&(peer.clone(), Track::ScreenAudio)].samples.len(), 2 * PREBUFFER_FRAMES);
    }
}
