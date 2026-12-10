//! Audio: shared computer sound, Opus over the same peer connections as video.
//!
//! Everything is 48 kHz interleaved stereo.

mod codec;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

pub use codec::{AudioMsg, start_decoder, start_encoder};
#[cfg(target_os = "linux")]
pub use linux::{AudioHandle, start_playback, start_system_audio};
#[cfg(windows)]
pub use windows::{AudioHandle, start_playback, start_system_audio};

use crate::signaling::PeerId;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 20 ms, the usual Opus frame for real-time audio.
pub const FRAME_SAMPLES: usize = 960;
/// Audio is held back this long before playing, to absorb network jitter.
const PREBUFFER_FRAMES: usize = SAMPLE_RATE as usize * 60 / 1000;
/// Beyond this much queued audio we skip ahead, so latency cannot grow without bound.
const MAX_BUFFER_FRAMES: usize = SAMPLE_RATE as usize * 200 / 1000;

/// What the local user chose to hear from one person.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeerAudio {
    pub muted: bool,
    /// 1.0 is unchanged.
    pub volume: f32,
}

impl Default for PeerAudio {
    fn default() -> Self {
        Self {
            muted: false,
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

/// Jitter buffers for every remote sharer, mixed into one stereo output.
#[derive(Default)]
pub struct Mixer {
    state: Mutex<MixerState>,
}

#[derive(Default)]
struct MixerState {
    tracks: HashMap<PeerId, TrackBuffer>,
    settings: HashMap<PeerId, PeerAudio>,
    hidden_streams: HashSet<PeerId>,
}

impl Mixer {
    /// Queues decoded stereo samples from one remote sharer.
    pub fn push(&self, peer: &PeerId, stereo: &[f32]) {
        let mut state = self.state.lock().unwrap();
        let buffer = state.tracks.entry(peer.clone()).or_default();
        buffer.samples.extend(stereo);
        let queued_frames = buffer.samples.len() / 2;
        if queued_frames > MAX_BUFFER_FRAMES {
            let excess = (queued_frames - PREBUFFER_FRAMES) * 2;
            buffer.samples.drain(..excess);
        }
    }

    #[cfg(test)]
    pub fn has_track(&self, peer: &PeerId) -> bool {
        self.state.lock().unwrap().tracks.contains_key(peer)
    }

    pub fn remove_peer(&self, peer: &PeerId) {
        self.state.lock().unwrap().tracks.remove(peer);
    }

    pub fn settings(&self, peer: &PeerId) -> PeerAudio {
        self.state.lock().unwrap().settings.get(peer).copied().unwrap_or_default()
    }

    pub fn set_settings(&self, peer: &PeerId, settings: PeerAudio) {
        self.state.lock().unwrap().settings.insert(peer.clone(), settings);
    }

    pub fn stream_hidden(&self, peer: &PeerId) -> bool {
        self.state.lock().unwrap().hidden_streams.contains(peer)
    }

    pub fn set_stream_hidden(&self, peer: &PeerId, hidden: bool) {
        let mut state = self.state.lock().unwrap();
        if hidden {
            state.hidden_streams.insert(peer.clone());
        } else {
            state.hidden_streams.remove(peer);
        }
    }

    /// Fills `out` (interleaved stereo) with the mix of every track ready to play.
    // ponytail: one lock per audio callback; per-track lock-free queues if it ever glitches.
    pub fn mix_into(&self, out: &mut [f32]) {
        out.fill(0.0);
        let mut guard = self.state.lock().unwrap();
        let MixerState { tracks, settings, hidden_streams } = &mut *guard;
        for (peer, buffer) in tracks.iter_mut() {
            let settings = settings.get(peer).copied().unwrap_or_default();
            let gain = if settings.muted || hidden_streams.contains(peer) { 0.0 } else { settings.volume };
            mix_track(buffer, gain, out);
        }
        for sample in out.iter_mut() {
            *sample = sample.clamp(-1.0, 1.0);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_a_stream_silences_only_that_peer_and_preserves_volume() {
        let mixer = Mixer::default();
        let hidden = "hidden".to_owned();
        let visible = "visible".to_owned();
        mixer.set_settings(&hidden, PeerAudio { volume: 0.5, ..Default::default() });
        mixer.set_stream_hidden(&hidden, true);
        let mut out = [0.0; 2];
        mixer.push(&hidden, &vec![0.5; 2 * PREBUFFER_FRAMES]);
        mixer.push(&visible, &vec![0.125; 2 * PREBUFFER_FRAMES]);
        mixer.mix_into(&mut out);
        assert_eq!(out, [0.125; 2]);
        mixer.set_stream_hidden(&hidden, false);
        mixer.mix_into(&mut out);
        assert_eq!(out, [0.375; 2]);
    }

    #[test]
    fn mixer_prebuffers_mutes_and_caps_latency() {
        let mixer = Mixer::default();
        let peer: PeerId = "peer".into();
        let mut out = vec![0.0; 2 * FRAME_SAMPLES];

        // Less than the prebuffer: silence.
        mixer.push(&peer, &vec![0.5; 2 * FRAME_SAMPLES]);
        mixer.mix_into(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));

        // Prebuffer full: plays, scaled by volume.
        mixer.push(&peer, &vec![0.5; 4 * FRAME_SAMPLES]);
        mixer.set_settings(&peer, PeerAudio { volume: 0.5, ..Default::default() });
        mixer.mix_into(&mut out);
        assert!(out.iter().all(|&s| (s - 0.25).abs() < 1e-6));

        // Muted: silent.
        mixer.set_settings(&peer, PeerAudio { muted: true, ..Default::default() });
        mixer.push(&peer, &vec![0.1; 2 * PREBUFFER_FRAMES]);
        mixer.mix_into(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));

        // A burst far beyond the cap is trimmed back to the prebuffer.
        mixer.push(&peer, &vec![0.1; 2 * 10 * MAX_BUFFER_FRAMES]);
        let state = mixer.state.lock().unwrap();
        assert_eq!(state.tracks[&peer].samples.len(), 2 * PREBUFFER_FRAMES);
    }
}
