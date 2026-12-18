//! Detects microphone speech that is only the speakers replaying system audio.

use std::collections::VecDeque;

pub const ECHO_CORR_THRESHOLD: f32 = 0.6;
pub const MAX_ECHO_DELAY_MS: u32 = 300;
const SILENT_SYSTEM_RMS: f32 = 0.001;
const CORRELATION_RATE: u32 = 4_000;

/// Samples per millisecond of the history (16 kHz, the VAD rate).
const HISTORY_SAMPLES_PER_MS: f64 = 16.0;
/// Twice the 30 s a mic segment is expected to reach, about 3.8 MB.
const HISTORY_CAPACITY: usize = 60 * 16_000;

/// True when `mic` is, for the most part, a delayed copy of `sys`.
///
/// Both signals end together. Any samples `sys` has beyond `mic.len()` are
/// lead-in heard before `mic[0]`, where the source of a delayed echo lives.
pub fn is_echo(mic: &[f32], sys: &[f32], sample_rate: u32) -> bool {
    if mic.is_empty() || rms(sys) <= SILENT_SYSTEM_RMS {
        return false;
    }
    // Correlating at 4 kHz keeps the pipeline thread free: a 16th of the work.
    let factor = (sample_rate / CORRELATION_RATE).max(1) as usize;
    let max_lag = (sample_rate as usize / factor) * MAX_ECHO_DELAY_MS as usize / 1000;
    let lead = sys.len().saturating_sub(mic.len()) / factor;
    let mic = downsample(mic, factor);
    let sys = downsample(sys, factor);

    // Aligned so that `reference[max_lag + n]` was heard at the same time as `mic[n]`.
    let mut reference = vec![0.0; mic.len() + max_lag];
    for (i, sample) in sys.into_iter().enumerate() {
        if let Some(slot) = (i + max_lag)
            .checked_sub(lead)
            .and_then(|j| reference.get_mut(j))
        {
            *slot = sample;
        }
    }
    let mut energy = Vec::with_capacity(reference.len() + 1);
    let mut total = 0.0f64;
    energy.push(total);
    for sample in &reference {
        total += f64::from(sample * sample);
        energy.push(total);
    }

    let mic_energy = f64::from(dot(&mic, &mic));
    (0..=max_lag).any(|lag| {
        let start = max_lag - lag;
        let norm = (mic_energy * (energy[start + mic.len()] - energy[start])).sqrt();
        norm > f64::EPSILON
            && f64::from(dot(&mic, &reference[start..start + mic.len()])) / norm
                >= f64::from(ECHO_CORR_THRESHOLD)
    })
}

/// Block averaging: a crude low-pass that is enough for correlating speech.
fn downsample(samples: &[f32], factor: usize) -> Vec<f32> {
    samples
        .chunks_exact(factor)
        .map(|block| block.iter().sum::<f32>() / factor as f32)
        .collect()
}

/// Summed in independent lanes so the compiler can vectorize it.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    const LANES: usize = 8;
    let (a_blocks, b_blocks) = (a.chunks_exact(LANES), b.chunks_exact(LANES));
    let tail: f32 = a_blocks
        .remainder()
        .iter()
        .zip(b_blocks.remainder())
        .map(|(x, y)| x * y)
        .sum();
    let mut sums = [0.0f32; LANES];
    for (x, y) in a_blocks.zip(b_blocks) {
        for i in 0..LANES {
            sums[i] += x[i] * y[i];
        }
    }
    sums.iter().sum::<f32>() + tail
}

fn rms(samples: &[f32]) -> f32 {
    (dot(samples, samples) / samples.len().max(1) as f32).sqrt()
}

/// Recent 16 kHz system audio, addressed on the VAD's session timeline.
#[derive(Default)]
pub struct SystemHistory {
    samples: VecDeque<f32>,
    /// Timeline position of `samples[0]`.
    first: usize,
}

impl SystemHistory {
    pub fn push(&mut self, samples: &[f32], start_ms: f64) {
        let start = position(start_ms).max(0) as usize;
        let end = self.first + self.samples.len();
        self.samples
            .extend(std::iter::repeat(0.0).take(start.saturating_sub(end)));
        // Anything already held is not repeated.
        self.samples
            .extend(samples.iter().skip(end.saturating_sub(start)));
        let excess = self.samples.len().saturating_sub(HISTORY_CAPACITY);
        self.samples.drain(..excess);
        self.first += excess;
    }

    /// Whether audio from `start_ms` onwards is still retained.
    pub fn covers(&self, start_ms: f64) -> bool {
        position(start_ms).max(0) as usize >= self.first
    }

    /// The window `[start_ms, end_ms)`, with silence wherever nothing is retained.
    pub fn slice(&self, start_ms: f64, end_ms: f64) -> Vec<f32> {
        (position(start_ms)..position(end_ms))
            .map(|at| {
                usize::try_from(at - self.first as i64)
                    .ok()
                    .and_then(|i| self.samples.get(i).copied())
                    .unwrap_or(0.0)
            })
            .collect()
    }
}

fn position(ms: f64) -> i64 {
    (ms * HISTORY_SAMPLES_PER_MS).round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 16_000;

    fn noise(len: usize, seed: u32, amplitude: f32) -> Vec<f32> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32 * 2.0 - 1.0) * amplitude
            })
            .collect()
    }

    /// `source` as heard `delay` samples later, attenuated, over mic self-noise.
    fn echo_of(source: &[f32], delay: usize, gain: f32) -> Vec<f32> {
        let hiss = noise(source.len(), 99, 0.005);
        (0..source.len())
            .map(|n| n.checked_sub(delay).map_or(0.0, |i| source[i] * gain) + hiss[n])
            .collect()
    }

    #[test]
    fn delayed_copy_is_echo() {
        let sys = noise(32_000, 1, 0.3);
        assert!(is_echo(&echo_of(&sys, 1_920, 0.3), &sys, RATE));
    }

    #[test]
    fn echo_whose_source_precedes_the_mic_segment_is_found_in_the_lead_in() {
        let lead = 4_800;
        let sys = noise(lead + 16_000, 1, 0.3);
        let heard = echo_of(&sys, 4_000, 0.3);
        assert!(is_echo(&heard[lead..], &sys, RATE));
    }

    #[test]
    fn delay_beyond_the_search_range_is_not_echo() {
        let sys = noise(32_000, 1, 0.3);
        assert!(!is_echo(&echo_of(&sys, 8_000, 0.3), &sys, RATE));
    }

    #[test]
    fn independent_signals_not_echo() {
        assert!(!is_echo(
            &noise(32_000, 2, 0.3),
            &noise(32_000, 3, 0.3),
            RATE
        ));
    }

    #[test]
    fn double_talk_keeps_the_users_speech() {
        let sys = noise(32_000, 1, 0.3);
        let own = noise(32_000, 2, 0.2);
        let mic: Vec<f32> = echo_of(&sys, 1_920, 0.2)
            .iter()
            .zip(&own)
            .map(|(e, o)| e + o)
            .collect();
        assert!(!is_echo(&mic, &sys, RATE));
    }

    #[test]
    fn silent_system_not_echo() {
        let sys = noise(32_000, 1, 0.0005);
        assert!(!is_echo(&echo_of(&sys, 0, 1.0), &sys, RATE));
        assert!(!is_echo(&noise(32_000, 2, 0.3), &[0.0; 32_000], RATE));
    }

    #[test]
    fn history_slice_returns_window() {
        let audio: Vec<f32> = (0..16_000).map(|n| n as f32).collect();
        let mut history = SystemHistory::default();
        history.push(&audio[..9_600], 0.0);
        history.push(&audio[9_600..], 600.0);
        assert_eq!(history.slice(500.0, 700.0), audio[8_000..11_200]);
        // Before the session and past its end there is only silence.
        let padded = history.slice(-1.0, 1.0);
        assert_eq!(padded[..16], [0.0; 16]);
        assert_eq!(padded[16..], audio[..16]);
        assert_eq!(history.slice(999.0, 1001.0)[16..], [0.0; 16]);
    }

    #[test]
    fn history_retains_a_thirty_second_segment_and_drops_old_audio() {
        let mut history = SystemHistory::default();
        for window in 0..150 {
            history.push(&[window as f32; 9_600], window as f64 * 600.0);
        }
        assert!(history.covers(90_000.0 - 30_300.0));
        let slice = history.slice(90_000.0 - 30_300.0, 90_000.0);
        assert_eq!((slice[0], slice[slice.len() - 1]), (99.0, 149.0));
        assert!(!history.covers(29_000.0));
        assert_eq!(history.samples.len(), HISTORY_CAPACITY);
    }
}
