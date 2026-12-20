//! Portable PCM helpers shared by every microphone backend: downmix to mono, streaming linear
//! resample to the 16 kHz the VAD/STT pipeline expects, and conversion to signed 16-bit LE bytes.

pub const TARGET_RATE: u32 = 16_000;

/// Averages interleaved frames down to mono.
pub fn to_mono(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return interleaved.to_vec();
    }
    interleaved
        .chunks_exact(channels)
        .map(|f| f.iter().sum::<f32>() / channels as f32)
        .collect()
}

/// Streaming linear resampler. Feed arbitrary chunk sizes; output is identical to resampling the
/// whole signal at once (no seams at chunk boundaries).
pub struct Resampler {
    step: f64, // input samples consumed per output sample
    pos: f64,  // position of the next output sample, relative to the current chunk (-1 = `prev`)
    prev: f32,
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        Self { step: in_rate.max(1) as f64 / out_rate.max(1) as f64, pos: 0.0, prev: 0.0 }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let n = input.len();
        let mut out = Vec::with_capacity((n as f64 / self.step) as usize + 2);
        if n == 0 {
            return out;
        }
        let sample = |i: isize| if i < 0 { self.prev } else { input[i as usize] };
        loop {
            let idx = self.pos.floor() as isize;
            if idx + 1 >= n as isize {
                break; // needs the next chunk
            }
            let frac = (self.pos - idx as f64) as f32;
            let (a, b) = (sample(idx), sample(idx + 1));
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = input[n - 1];
        out
    }
}

/// Clamps to [-1, 1] and encodes as signed 16-bit little-endian.
pub fn f32_to_s16le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
    }
    out
}

pub fn i16_to_f32(s: i16) -> f32 {
    s as f32 / 32768.0
}

pub fn u16_to_f32(s: u16) -> f32 {
    (s as f32 - 32768.0) / 32768.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f32, n: usize) -> Vec<f32> {
        (0..n).map(|i| (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin() * 0.5).collect()
    }

    #[test]
    fn stereo_downmix_averages_channels() {
        assert_eq!(to_mono(&[1.0, 0.0, 0.5, 0.5], 2), vec![0.5, 0.5]);
        assert_eq!(to_mono(&[0.25, 0.75], 1), vec![0.25, 0.75]);
    }

    #[test]
    fn resample_48k_to_16k_has_one_third_the_samples_and_keeps_level() {
        let mut r = Resampler::new(48_000, TARGET_RATE);
        let out = r.process(&vec![0.3; 4800]);
        assert!((out.len() as i32 - 1600).abs() <= 2, "{}", out.len());
        assert!(out[2..].iter().all(|v| (v - 0.3).abs() < 1e-4));
    }

    #[test]
    fn chunked_resampling_matches_whole_signal_resampling() {
        let x = sine(44_100, 440.0, 8820);
        let whole = Resampler::new(44_100, TARGET_RATE).process(&x);
        let mut r = Resampler::new(44_100, TARGET_RATE);
        let mut parts = Vec::new();
        for c in x.chunks(441) {
            parts.extend(r.process(c));
        }
        assert_eq!(whole.len(), parts.len());
        for (a, b) in whole.iter().zip(&parts) {
            assert!((a - b).abs() < 1e-5);
        }
    }

    #[test]
    fn resampling_preserves_pitch() {
        // 440 Hz at 48k -> 16k: count zero crossings over 1 s (~2 per cycle).
        let out = Resampler::new(48_000, TARGET_RATE).process(&sine(48_000, 440.0, 48_000));
        let crossings = out.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        assert!((crossings as i32 - 440).abs() <= 3, "{crossings}");
    }

    #[test]
    fn upsampling_8k_works_too() {
        let out = Resampler::new(8_000, TARGET_RATE).process(&vec![0.1; 800]);
        assert!((out.len() as i32 - 1600).abs() <= 2, "{}", out.len());
    }

    #[test]
    fn s16_conversion_clamps_and_roundtrips() {
        assert_eq!(f32_to_s16le(&[2.0, -2.0, 0.0]), [0xFF, 0x7F, 0x01, 0x80, 0, 0]);
        assert!((i16_to_f32(16384) - 0.5).abs() < 1e-4);
        assert!((u16_to_f32(32768)).abs() < 1e-6);
    }
}
