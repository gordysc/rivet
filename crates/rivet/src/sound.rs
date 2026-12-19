//! Synthesized notification chime and non-blocking audio playback.
//!
//! Generates a short, gentle two-note chime directly in PCM samples so Rivet ships no third-party
//! audio files. Playback runs off the UI thread through Rune's [`AudioClipPlayer`], and silently
//! degrades if the computer has no audio output device.

use std::f32::consts::TAU;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rune::{AudioClip, AudioClipPlayer};
use tokio::runtime::Handle;

/// Output sample rate for the synthesized notification chime, in hertz.
pub const SAMPLE_RATE: u32 = 48_000;

/// Total duration of the synthesized notification chime, in milliseconds.
pub const DURATION_MS: u32 = 240;

/// Minimum interval between consecutive chimes so bursts never layer harshly.
const MIN_GAP: Duration = Duration::from_millis(400);

/// Peak amplitude of the synthesized chime so it stays calm beside system audio.
const PEAK_GAIN: f32 = 0.24;

/// One synthesized tone inside the chime.
struct Tone {
    /// When the note begins, in seconds from the start of the clip.
    start: f32,
    /// Fundamental frequency in hertz.
    freq: f32,
    /// Relative loudness of this note before final normalization.
    gain: f32,
    /// Exponential decay rate per second.
    decay: f32,
    /// Soft second-harmonic weight (octave above fundamental).
    harmonic2: f32,
    /// Subtle third-harmonic weight (octave + fifth above fundamental).
    harmonic3: f32,
}

/// Two warm bell-like notes a perfect fifth apart (D5 -> A5).
const NOTES: [Tone; 2] = [
    Tone { start: 0.0, freq: 587.33, gain: 0.85, decay: 18.0, harmonic2: 0.22, harmonic3: 0.05 },
    Tone { start: 0.058, freq: 880.0, gain: 1.0, decay: 14.5, harmonic2: 0.16, harmonic3: 0.03 },
];

/// Generates mono `f32` PCM samples at [`SAMPLE_RATE`] for Rivet's notification chime.
///
/// Pure and deterministic: uses raised-cosine attack and tail envelopes so the waveform begins
/// and ends cleanly at zero without clicks.
#[must_use]
pub fn chime_pcm() -> Vec<f32> {
    let total_frames = ((u64::from(SAMPLE_RATE) * u64::from(DURATION_MS)) / 1_000) as usize;
    let sr = SAMPLE_RATE as f32;
    let duration_secs = total_frames as f32 / sr;
    let attack_secs = 0.004;
    let release_secs = 0.012;

    let mut samples = vec![0.0_f32; total_frames];
    let mut peak = 0.0_f32;

    for (index, slot) in samples.iter_mut().enumerate() {
        let t = index as f32 / sr;
        let mut value = 0.0_f32;
        for note in &NOTES {
            if t < note.start {
                continue;
            }
            let local = t - note.start;
            // Raised-cosine attack over `attack_secs` prevents an audible click on note onset.
            let attack = if local < attack_secs { 0.5 - 0.5 * (std::f32::consts::PI * local / attack_secs).cos() } else { 1.0 };
            let env = attack * (-local * note.decay).exp();
            let phase = TAU * note.freq * local;
            let wave = phase.sin() + note.harmonic2 * (2.0 * phase).sin() + note.harmonic3 * (3.0 * phase).sin();
            value += note.gain * env * wave;
        }
        // Taper the final `release_secs` smoothly to zero.
        let tail = duration_secs - t;
        if tail < release_secs {
            let ratio = (tail / release_secs).clamp(0.0, 1.0);
            value *= 0.5 - 0.5 * (std::f32::consts::PI * ratio).cos();
        }
        peak = peak.max(value.abs());
        *slot = value;
    }

    if peak > 0.0 {
        let scale = PEAK_GAIN / peak;
        for sample in &mut samples {
            *sample = (*sample * scale).clamp(-1.0, 1.0);
        }
    }
    samples
}

/// Returns the shared decoded [`AudioClip`] for Rivet's chime, building it once on first use.
fn chime_clip() -> Option<AudioClip> {
    static CLIP: OnceLock<Option<AudioClip>> = OnceLock::new();
    CLIP.get_or_init(|| AudioClip::from_pcm_f32(SAMPLE_RATE, 1, chime_pcm()).ok()).clone()
}

/// Shared state protected by a mutex so playback stays serialized off the UI thread.
#[derive(Default)]
struct PlayerState {
    /// Live clip player kept warm after first playback so subsequent chimes have no open delay.
    player: Option<AudioClipPlayer>,
    /// When the last chime started, for rate-limiting rapid bursts.
    last_played: Option<Instant>,
}

/// Plays Rivet's synthesized chime on a background worker thread without blocking the window.
#[derive(Clone)]
pub struct SoundPlayer {
    /// Background Tokio runtime whose blocking pool opens and triggers audio output.
    runtime: Handle,
    /// Cached player and debounce timestamp shared across background tasks.
    state: Arc<Mutex<PlayerState>>,
}

impl SoundPlayer {
    /// Creates a player that dispatches audio work onto `runtime`.
    #[must_use]
    pub fn new(runtime: Handle) -> Self {
        Self { runtime, state: Arc::new(Mutex::new(PlayerState::default())) }
    }

    /// Triggers one chime off the UI thread, skipping if another chime played recently.
    pub fn play(&self) {
        let state = Arc::clone(&self.state);
        self.runtime.spawn_blocking(move || {
            let now = Instant::now();
            // Recover from a poisoned mutex rather than panicking on a background audio thread.
            let mut guard = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.last_played.is_some_and(|prev| now.saturating_duration_since(prev) < MIN_GAP) {
                return;
            }
            if guard.player.is_none() {
                let Some(clip) = chime_clip() else { return };
                match AudioClipPlayer::open(clip) {
                    Ok(player) => guard.player = Some(player),
                    Err(error) => {
                        tracing::debug!(%error, "notification audio output unavailable");
                        return;
                    }
                }
            }
            if let Some(player) = &guard.player {
                player.stop();
                player.play();
                guard.last_played = Some(now);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests verifying the synthesized notification chime waveform properties.

    use super::*;

    /// Checks sample count, finite range, non-silence, and click-free start/end boundaries.
    #[test]
    fn chime_waveform_is_bounded_non_silent_and_clean_at_edges() {
        let samples = chime_pcm();
        assert_eq!(samples.len(), ((u64::from(SAMPLE_RATE) * u64::from(DURATION_MS)) / 1_000) as usize);
        assert!(samples.iter().all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
        let peak = samples.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        assert!(peak > 0.1 && peak <= PEAK_GAIN + 0.01, "expected calm peak near {PEAK_GAIN}, got {peak}");
        assert!(samples[0].abs() < 1e-5, "waveform starts at zero");
        assert!(samples.last().copied().unwrap_or(1.0).abs() < 1e-3, "waveform tapers near zero");
    }
}
