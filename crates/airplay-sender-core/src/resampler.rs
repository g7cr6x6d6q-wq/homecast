//! Streaming sample-rate / channel converter for the real-time path.
//!
//! WASAPI shared-mode loopback is almost always 48 kHz float → i16.
//! AirPlay ALAC wants 44.1 kHz stereo. Naive linear interpolation aliases
//! and sounds slightly harsh; this module uses:
//! 1. A stereo biquad low-pass near the *output* Nyquist (anti-alias)
//! 2. Catmull–Rom cubic Hermite interpolation (4-point)
//!
//! API is push-based so it fits the 8 ms ALAC frame loop without fixed
//! block sizes.

/// Streaming resampler: optional LPF + cubic Hermite + channel map.
pub struct StreamingResampler {
    in_rate: u32,
    out_rate: u32,
    in_ch: usize,
    out_ch: usize,
    /// Interleaved leftover input (after LPF), at least 4 frames kept for Hermite.
    leftover: Vec<i16>,
    /// Fractional read position in *frames* within leftover.
    phase: f64,
    step: f64,
    /// Per-channel biquad LPF (input rate).
    lpf: Vec<Biquad>,
}

impl StreamingResampler {
    pub fn new(in_rate: u32, out_rate: u32, in_ch: usize, out_ch: usize) -> Self {
        let in_rate = in_rate.max(1);
        let out_rate = out_rate.max(1);
        let in_ch = in_ch.max(1);
        let out_ch = out_ch.max(1);

        // Cutoff slightly below output Nyquist when downsampling; open when upsampling.
        let nyquist_out = out_rate as f64 * 0.5;
        let cutoff = if in_rate > out_rate {
            (nyquist_out * 0.90).min(in_rate as f64 * 0.45)
        } else {
            in_rate as f64 * 0.45
        };

        let mut lpf = Vec::with_capacity(in_ch);
        for _ in 0..in_ch {
            lpf.push(Biquad::lowpass(in_rate as f64, cutoff, 0.707));
        }

        Self {
            in_rate,
            out_rate,
            in_ch,
            out_ch,
            leftover: Vec::with_capacity(8192),
            phase: 1.0, // start at frame 1 so y0 exists after first fill
            step: in_rate as f64 / out_rate as f64,
            lpf,
        }
    }

    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// A missing capture interval breaks sample continuity. Start fresh rather
    /// than interpolating across an old waveform when the endpoint wakes up.
    pub fn reset(&mut self) {
        self.leftover.clear();
        self.phase = 1.0;
        for filter in &mut self.lpf {
            filter.z1 = 0.0;
            filter.z2 = 0.0;
        }
    }

    /// Append interleaved capture samples; append as many output samples as possible.
    pub fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        if input.is_empty() {
            return;
        }

        // Low-pass then append to leftover
        let filtered = self.filter_interleaved(input);
        self.leftover.extend_from_slice(&filtered);

        let in_ch = self.in_ch;
        let out_ch = self.out_ch;
        let step = self.step;

        loop {
            // Need frames [i-1, i, i+1, i+2] for cubic at phase in [i, i+1)
            let i = self.phase.floor() as isize;
            if i < 1 {
                self.phase = 1.0;
                continue;
            }
            let i = i as usize;
            // frames needed: i-1, i, i+1, i+2  → last index (i+2)*in_ch + (in_ch-1)
            if (i + 3) * in_ch > self.leftover.len() {
                break;
            }

            let t = self.phase - i as f64;
            let t2 = t * t;
            let t3 = t2 * t;

            for c in 0..out_ch {
                let src_c = c.min(in_ch - 1);
                let y0 = self.sample_at(i - 1, src_c);
                let y1 = self.sample_at(i, src_c);
                let y2 = self.sample_at(i + 1, src_c);
                let y3 = self.sample_at(i + 2, src_c);

                // Catmull–Rom cubic
                let s = 0.5
                    * (2.0 * y1
                        + (-y0 + y2) * t
                        + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
                        + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3);

                out.push(s.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
            }

            self.phase += step;
        }

        // Drop frames that are no longer needed (keep from frame i-1 onward)
        let keep_from = (self.phase.floor() as isize - 1).max(0) as usize;
        if keep_from > 0 {
            let drop_n = keep_from * in_ch;
            if drop_n <= self.leftover.len() {
                self.leftover.drain(..drop_n);
                self.phase -= keep_from as f64;
            }
        }
    }

    #[inline]
    fn sample_at(&self, frame: usize, ch: usize) -> f64 {
        self.leftover[frame * self.in_ch + ch] as f64
    }

    fn filter_interleaved(&mut self, input: &[i16]) -> Vec<i16> {
        let ch = self.in_ch;
        let mut out = Vec::with_capacity(input.len());
        let frames = input.len() / ch;
        for f in 0..frames {
            for c in 0..ch {
                let x = input[f * ch + c] as f64;
                let y = self.lpf[c].process(x);
                out.push(y.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
            }
        }
        // Trailing partial frame (shouldn't happen) — pass through filtered mono
        let rem = input.len() % ch;
        if rem != 0 {
            let base = frames * ch;
            for c in 0..rem {
                let x = input[base + c] as f64;
                let y = self.lpf[c].process(x);
                out.push(y.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
            }
        }
        out
    }
}

/// Direct-form I biquad.
#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    /// RBJ cookbook low-pass.
    fn lowpass(sample_rate: f64, cutoff_hz: f64, q: f64) -> Self {
        let sr = sample_rate.max(1.0);
        let mut f0 = cutoff_hz.clamp(20.0, sr * 0.49);
        if f0 >= sr * 0.49 {
            f0 = sr * 0.49;
        }
        let w0 = 2.0 * std::f64::consts::PI * f0 / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q.max(0.1));

        let b0 = (1.0 - cos_w0) / 2.0;
        let b1 = 1.0 - cos_w0;
        let b2 = (1.0 - cos_w0) / 2.0;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        // Transposed direct form II
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_after_capture_gap_removes_previous_waveform_and_filter_history() {
        let mut resumed = StreamingResampler::new(48000, 44100, 2, 2);
        resumed.push(&vec![30000; 960], &mut Vec::new());
        resumed.reset();
        let new_audio: Vec<i16> = (0..960).map(|i| if i % 2 == 0 { 1200 } else { -1200 }).collect();
        let mut actual = Vec::new();
        resumed.push(&new_audio, &mut actual);
        let mut expected = Vec::new();
        StreamingResampler::new(48000, 44100, 2, 2).push(&new_audio, &mut expected);
        assert_eq!(actual, expected);
    }

    #[test]
    fn downsample_48k_to_441_produces_samples() {
        let mut rs = StreamingResampler::new(48000, 44100, 2, 2);
        // 480 stereo frames @ 48k ≈ 10 ms → ~441 samples @ 44.1k
        let mut input = Vec::new();
        for n in 0..480 {
            let t = n as f64 / 48000.0;
            let s = (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 10000.0;
            input.push(s as i16);
            input.push(s as i16);
        }
        let mut out = Vec::new();
        rs.push(&input, &mut out);
        // Expect roughly 480 * 44100/48000 * 2 ≈ 882 samples
        assert!(out.len() > 700, "got {} samples", out.len());
        assert_eq!(out.len() % 2, 0);
        // Should not be all zeros
        assert!(out.iter().any(|&s| s.abs() > 100));
    }

    #[test]
    fn identity_rate_still_works() {
        let mut rs = StreamingResampler::new(44100, 44100, 2, 2);
        let input: Vec<i16> = (0..704).map(|i| (i % 1000) as i16).collect();
        let mut out = Vec::new();
        rs.push(&input, &mut out);
        // Need a few frames of history before output starts
        let mut more = Vec::new();
        rs.push(&input, &mut more);
        out.extend(more);
        assert!(out.len() >= 600);
    }
}
