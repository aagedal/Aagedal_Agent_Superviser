//! Lightweight pure-Rust speech DSP:
//! - Far-end Acoustic Echo Cancellation (NLMS adaptive filter + double-talk detector) to prevent
//!   system-audio speaker bleed from being double-transcribed on the microphone channel during
//!   `Mic + System` meetings without headphones (inspired by `fastrepl/anarlog`'s `crates/aec`).
//! - Gentle peak-limited RMS normalization for quiet microphones (`normalize_speech_chunk`).

use std::collections::VecDeque;

/// Number of FIR taps at 16 kHz (256 taps = 16 ms acoustic impulse window).
const NLMS_TAPS: usize = 256;
/// Step size for NLMS adaptation (conservative for stability during speech).
const NLMS_MU: f32 = 0.22;
/// Regularization epsilon to prevent divide-by-zero on quiet far-end frames.
const NLMS_EPS: f32 = 1e-4;
/// Maximum queued far-end reference samples (~1 second at 16 kHz) to bound memory & latency skew.
const MAX_FAR_END_QUEUE: usize = 16_000;

/// Real-time 16 kHz mono Normalized Least Mean Squares (NLMS) Acoustic Echo Canceller with
/// energy-based double-talk protection.
#[derive(Debug, Clone)]
pub struct AcousticEchoCanceller {
    weights: Vec<f32>,
    far_window: Vec<f32>,
    far_pos: usize,
    far_queue: VecDeque<f32>,
    far_energy_ema: f32,
    near_energy_ema: f32,
}

impl Default for AcousticEchoCanceller {
    fn default() -> Self {
        Self::new()
    }
}

impl AcousticEchoCanceller {
    pub fn new() -> Self {
        Self {
            weights: vec![0.0; NLMS_TAPS],
            far_window: vec![0.0; NLMS_TAPS],
            far_pos: 0,
            far_queue: VecDeque::with_capacity(4096),
            far_energy_ema: 0.0,
            near_energy_ema: 0.0,
        }
    }

    /// Clears buffered far-end reference audio and energy estimators (e.g. across a pause/resume
    /// boundary) so stale pre-pause audio is not correlated with post-resume microphone frames.
    pub fn reset_stream_state(&mut self) {
        self.far_queue.clear();
        self.far_window.fill(0.0);
        self.far_pos = 0;
        self.far_energy_ema = 0.0;
        self.near_energy_ema = 0.0;
    }

    /// Feeds far-end reference samples (system audio playback at 16 kHz mono).
    pub fn feed_far_end(&mut self, sys_16k: &[f32]) {
        if sys_16k.is_empty() {
            return;
        }
        let slice = &sys_16k[sys_16k.len().saturating_sub(MAX_FAR_END_QUEUE)..];
        let excess = self
            .far_queue
            .len()
            .saturating_add(slice.len())
            .saturating_sub(MAX_FAR_END_QUEUE);
        if excess > 0 {
            let drain_n = excess.min(self.far_queue.len());
            self.far_queue.drain(..drain_n);
        }
        self.far_queue
            .extend(slice.iter().map(|&s| if s.is_finite() { s } else { 0.0 }));
    }

    /// Cancels correlated far-end speaker echo from `mic_16k` (near-end microphone at 16 kHz mono),
    /// preserving near-end speech via double-talk detection.
    pub fn process_near_end(&mut self, mic_16k: &[f32]) -> Vec<f32> {
        if mic_16k.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(mic_16k.len());

        for &raw_near in mic_16k {
            let near = if raw_near.is_finite() { raw_near } else { 0.0 };
            let raw_far = self.far_queue.pop_front().unwrap_or(0.0);
            let far = if raw_far.is_finite() { raw_far } else { 0.0 };

            // Insert `far` into circular reference window.
            self.far_window[self.far_pos] = far;

            // Compute predicted echo `y = w^T x` and reference frame power `x^T x`.
            let mut pred = 0.0f32;
            let mut ref_power = 0.0f32;
            let mut idx = self.far_pos;
            for &w in &self.weights {
                let x = self.far_window[idx];
                pred += w * x;
                ref_power += x * x;
                idx = if idx == 0 { NLMS_TAPS - 1 } else { idx - 1 };
            }

            let err = if pred.is_finite() { near - pred } else { near };

            // Track smoothed far-end and near-end energies for double-talk detection.
            self.far_energy_ema = 0.985 * self.far_energy_ema + 0.015 * (far * far);
            self.near_energy_ema = 0.985 * self.near_energy_ema + 0.015 * (near * near);

            // Only adapt weights when far-end is active and near-end is not strongly dominating
            // (prevents near-end speech from corrupting the echo filter).
            let far_active = ref_power > 1e-4 && self.far_energy_ema > 1e-5;
            let double_talk = self.near_energy_ema > self.far_energy_ema * 2.5 + 2e-3;
            if far_active && !double_talk {
                let step = (NLMS_MU * err) / (ref_power + NLMS_EPS);
                if step.is_finite() {
                    let mut w_idx = self.far_pos;
                    for w in &mut self.weights {
                        let updated = *w + step * self.far_window[w_idx];
                        if updated.is_finite() {
                            *w = updated.clamp(-2.0, 2.0);
                        }
                        w_idx = if w_idx == 0 { NLMS_TAPS - 1 } else { w_idx - 1 };
                    }
                }
            }

            self.far_pos = (self.far_pos + 1) % NLMS_TAPS;
            out.push(if err.is_finite() { err.clamp(-1.0, 1.0) } else { 0.0 });
        }

        out
    }
}

/// Applies gentle RMS normalization to a 16 kHz mono speech chunk without amplifying background
/// silence or clipping peaks.
pub fn normalize_speech_chunk(samples: &[f32], target_rms: f32, max_gain: f32) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let sanitize = |s: f32| if s.is_finite() { s } else { 0.0 };
    let mean_sq = samples
        .iter()
        .map(|&s| {
            let v = sanitize(s);
            v * v
        })
        .sum::<f32>()
        / samples.len() as f32;
    let rms = mean_sq.sqrt();
    if !rms.is_finite() || rms < 0.004 || rms >= target_rms {
        return samples.iter().map(|&s| sanitize(s)).collect();
    }
    let peak = samples.iter().fold(0.0f32, |m, &s| m.max(sanitize(s).abs()));
    let peak_cap = if peak > 1e-5 { 0.95 / peak } else { max_gain };
    let gain = (target_rms / rms).min(max_gain).min(peak_cap).max(1.0);
    if !gain.is_finite() || (gain - 1.0).abs() < 0.05 {
        return samples.iter().map(|&s| sanitize(s)).collect();
    }
    samples
        .iter()
        .map(|&s| (sanitize(s) * gain).clamp(-1.0, 1.0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aec_suppresses_delayed_far_end_echo() {
        let mut aec = AcousticEchoCanceller::new();
        let n = 8_000;
        // Synthetic broadband far-end signal (sum of incommensurate sinusoids).
        let far: Vec<f32> = (0..n)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                0.25 * (t * 230.0 * std::f32::consts::TAU).sin()
                    + 0.2 * (t * 617.0 * std::f32::consts::TAU).sin()
                    + 0.15 * (t * 1319.0 * std::f32::consts::TAU).sin()
            })
            .collect();
        // Simulated acoustic echo: delayed by 32 samples (2 ms) at 0.6x gain.
        let delay = 32;
        let mut mic = vec![0.0f32; n];
        for i in delay..n {
            mic[i] = 0.6 * far[i - delay];
        }

        aec.feed_far_end(&far);
        let cleaned = aec.process_near_end(&mic);

        // Compare residual energy in the second half (after filter convergence).
        let raw_energy: f32 = mic[4000..].iter().map(|s| s * s).sum();
        let clean_energy: f32 = cleaned[4000..].iter().map(|s| s * s).sum();
        assert!(
            clean_energy < raw_energy * 0.05,
            "expected >13 dB echo suppression: raw={raw_energy:.4}, clean={clean_energy:.4}"
        );
    }

    #[test]
    fn normalizer_boosts_quiet_speech_without_clipping_or_amplifying_silence() {
        let silence = vec![0.0005f32; 480];
        assert_eq!(normalize_speech_chunk(&silence, 0.12, 4.0), silence);

        let quiet: Vec<f32> = (0..1600)
            .map(|i| (i as f32 / 16_000.0 * 300.0 * std::f32::consts::TAU).sin() * 0.04)
            .collect();
        let boosted = normalize_speech_chunk(&quiet, 0.12, 4.0);
        let peak = boosted.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.10 && peak <= 0.96, "unexpected boosted peak {peak}");
    }

    #[test]
    fn aec_and_normalizer_resist_non_finite_samples_and_enforce_queue_cap() {
        let mut aec = AcousticEchoCanceller::new();
        let big_burst = vec![0.1f32; MAX_FAR_END_QUEUE * 2 + 123];
        aec.feed_far_end(&big_burst);
        assert!(aec.far_queue.len() <= MAX_FAR_END_QUEUE);

        aec.feed_far_end(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.2]);
        let out = aec.process_near_end(&[f32::NAN, 0.1, f32::INFINITY, 0.2]);
        assert!(out.iter().all(|s| s.is_finite()));

        let norm = normalize_speech_chunk(&[f32::NAN, 0.05, f32::INFINITY, -0.05], 0.12, 4.0);
        assert!(norm.iter().all(|s| s.is_finite()));
    }
}
