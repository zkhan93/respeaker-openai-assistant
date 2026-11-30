//! Time difference of arrival between mic pairs: GCC-PHAT.
//!
//! For every pair, the cross-power spectrum `A·conj(B)` is **summed over the
//! frames of a window** and only then reduced to phase (the PHAT weighting).
//! Summing first lets loud frames — speech — outvote quiet ones, which is
//! the robust form ("averaged GCC-PHAT"); whitening each frame separately
//! would give a frame of room noise the same vote as a word.
//!
//! The correlation is then evaluated **directly at candidate delays**,
//! `cc(τ) = Σₖ Re(Rₖ·e^{iωₖτ})`, rather than by an inverse FFT. A pair can
//! only see delays up to its baseline over the speed of sound — under four
//! samples on the ReSpeaker — so the search is a few hundred points at a
//! sixteenth of a sample, refined by a parabola. That is exact interpolation
//! where it matters and no 16× zero-padded IFFT for the rest.
//!
//! ## Band-limited, on purpose
//!
//! Only bins between [`BAND_HZ`] count. Measured on pi-bot, the AC108's idle
//! noise is 93 % above 4 kHz and **coherent across channels** (DIRECTION-SPEC
//! §8.1). PHAT gives every bin equal weight, so those bins vote for zero lag
//! and drag every pair to 0 µs — the first analysis of real data failed
//! exactly so, and `direction-*.wav` carries that noise to keep it failing
//! for any implementation that forgets. Below 300 Hz the wavelength is
//! metres against a baseline of centimetres: no phase information, just noise.

use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};

/// The speech band. See the module docs for why the edges are where they are.
pub const BAND_HZ: (f64, f64) = (300.0, 3500.0);

/// Delay search resolution, as a fraction of a sample, before refinement.
const SEARCH_STEPS_PER_SAMPLE: f64 = 16.0;

/// One pair's answer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tdoa {
    /// `t_a − t_b`: positive when the sound reached `b` first.
    pub seconds: f64,
    /// Phase agreement at that delay, `−1..=1`: the mean over in-band bins
    /// of `cos(phase error)`. 1 is one clean plane wave; a few tenths is
    /// what uncorrelated noise scores by chance.
    pub coherence: f64,
}

/// Accumulates cross-spectra for every pair of an N-channel array.
pub struct GccPhat {
    rate: f64,
    frame: usize,
    window: Vec<f32>,
    fft: Arc<dyn RealToComplex<f32>>,
    input: Vec<f32>,
    scratch: Vec<Complex<f32>>,
    spectra: Vec<Vec<Complex<f32>>>,
    /// Bins inside [`BAND_HZ`]: `first_bin .. first_bin + omegas.len()`.
    first_bin: usize,
    /// Angular frequency of each in-band bin, rad/s.
    omegas: Vec<f64>,
    pairs: Vec<(usize, usize)>,
    /// Per pair, per in-band bin: Σ over frames of `A·conj(B)`.
    sums: Vec<Vec<Complex<f64>>>,
    frames: usize,
}

impl GccPhat {
    /// `frame` samples per FFT; `pairs` as `(a, b)` channel indices.
    pub fn new(rate: u32, frame: usize, channels: usize, pairs: Vec<(usize, usize)>) -> Self {
        assert!(
            frame.is_power_of_two() && frame >= 64,
            "frame must be a power of two"
        );
        assert!(pairs
            .iter()
            .all(|&(a, b)| a < channels && b < channels && a != b));
        let rate = f64::from(rate);
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(frame);
        let bin_hz = rate / frame as f64;
        let first_bin = (BAND_HZ.0 / bin_hz).ceil() as usize;
        let last_bin = ((BAND_HZ.1 / bin_hz).floor() as usize).min(frame / 2 - 1);
        let omegas = (first_bin..=last_bin)
            .map(|k| 2.0 * std::f64::consts::PI * k as f64 * bin_hz)
            .collect::<Vec<_>>();
        // Hann: a frame's edges are a cut through speech, and an unwindowed
        // cut is a click in every bin.
        let window = (0..frame)
            .map(|i| {
                let x = std::f64::consts::PI * 2.0 * i as f64 / frame as f64;
                (0.5 - 0.5 * x.cos()) as f32
            })
            .collect();
        Self {
            rate,
            frame,
            window,
            input: fft.make_input_vec(),
            scratch: fft.make_scratch_vec(),
            spectra: (0..channels).map(|_| fft.make_output_vec()).collect(),
            fft,
            first_bin,
            sums: vec![vec![Complex::new(0.0, 0.0); omegas.len()]; pairs.len()],
            omegas,
            pairs,
            frames: 0,
        }
    }

    pub fn frames(&self) -> usize {
        self.frames
    }

    pub fn reset(&mut self) {
        self.sums
            .iter_mut()
            .for_each(|s| s.fill(Complex::new(0.0, 0.0)));
        self.frames = 0;
    }

    /// Add one frame: `channels[c]` is `frame` samples of channel `c`.
    pub fn accumulate(&mut self, channels: &[&[f32]]) {
        assert_eq!(channels.len(), self.spectra.len());
        for (samples, spectrum) in channels.iter().zip(self.spectra.iter_mut()) {
            assert_eq!(samples.len(), self.frame);
            for ((dst, &x), &w) in self.input.iter_mut().zip(samples.iter()).zip(&self.window) {
                *dst = x * w;
            }
            self.fft
                .process_with_scratch(&mut self.input, spectrum, &mut self.scratch)
                .expect("buffer sizes come from the plan");
        }
        for (&(a, b), sum) in self.pairs.iter().zip(self.sums.iter_mut()) {
            let (sa, sb) = (&self.spectra[a], &self.spectra[b]);
            for (i, acc) in sum.iter_mut().enumerate() {
                let k = self.first_bin + i;
                let cross = sa[k] * sb[k].conj();
                *acc += Complex::new(f64::from(cross.re), f64::from(cross.im));
            }
        }
        self.frames += 1;
    }

    /// The best delay for every pair, searched within `±max_delay_s[p]`
    /// (plus one sample of slack, so a source exactly end-on is not clipped
    /// at the edge). `None` before any frame was added.
    pub fn tdoas(&self, max_delay_s: &[f64]) -> Option<Vec<Tdoa>> {
        assert_eq!(max_delay_s.len(), self.pairs.len());
        if self.frames == 0 {
            return None;
        }
        Some(
            self.sums
                .iter()
                .zip(max_delay_s)
                .map(|(sum, &max)| self.peak(sum, max + 1.0 / self.rate))
                .collect(),
        )
    }

    fn peak(&self, sum: &[Complex<f64>], limit_s: f64) -> Tdoa {
        // PHAT: keep the phase, drop the magnitude. A bin with no energy at
        // all contributes nothing rather than a random unit phasor.
        let phat: Vec<Complex<f64>> = sum
            .iter()
            .map(|s| {
                let m = s.norm();
                if m > 0.0 {
                    s / m
                } else {
                    Complex::new(0.0, 0.0)
                }
            })
            .collect();
        let bins = phat.len().max(1) as f64;
        let cc = |tau: f64| -> f64 {
            phat.iter()
                .zip(&self.omegas)
                .map(|(r, &w)| {
                    let (s, c) = (w * tau).sin_cos();
                    r.re * c - r.im * s
                })
                .sum::<f64>()
                / bins
        };

        let step = 1.0 / (self.rate * SEARCH_STEPS_PER_SAMPLE);
        let n = (limit_s / step).ceil() as i64;
        let (mut best_i, mut best) = (0_i64, f64::NEG_INFINITY);
        for i in -n..=n {
            let v = cc(i as f64 * step);
            if v > best {
                (best_i, best) = (i, v);
            }
        }
        // Parabola through the best point and its neighbours: the true peak
        // of a smooth correlation lies between grid points.
        let tau = best_i as f64 * step;
        let (left, right) = (cc(tau - step), cc(tau + step));
        let denom = left - 2.0 * best + right;
        let offset = if denom < 0.0 {
            (0.5 * (left - right) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let seconds = tau + offset * step;
        Tdoa {
            seconds,
            coherence: cc(seconds),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const RATE: u32 = 16_000;

    /// Deterministic white-ish noise: xorshift, so tests need no `rand`.
    pub(crate) fn noise(seed: u64, n: usize) -> Vec<f64> {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
            })
            .collect()
    }

    /// `x` delayed by `seconds` (fractional), via a phase shift on a padded
    /// FFT — the same construction the fixture generator uses.
    pub(crate) fn delayed(x: &[f64], seconds: f64) -> Vec<f64> {
        let pad = 256;
        let n = (x.len() + 2 * pad).next_power_of_two();
        let mut planner = RealFftPlanner::<f64>::new();
        let (fwd, inv) = (planner.plan_fft_forward(n), planner.plan_fft_inverse(n));
        let mut buf = vec![0.0; n];
        buf[pad..pad + x.len()].copy_from_slice(x);
        let mut spec = fwd.make_output_vec();
        fwd.process(&mut buf, &mut spec).unwrap();
        for (k, c) in spec.iter_mut().enumerate() {
            let w = 2.0 * std::f64::consts::PI * k as f64 * f64::from(RATE) / n as f64;
            *c *= Complex::from_polar(1.0, -w * seconds);
        }
        // The Nyquist bin of a real signal must stay real.
        if let Some(last) = spec.last_mut() {
            last.im = 0.0;
        }
        inv.process(&mut spec, &mut buf).unwrap();
        buf[pad..pad + x.len()]
            .iter()
            .map(|v| v / n as f64)
            .collect()
    }

    fn run(a: &[f64], b: &[f64], max_s: f64) -> Tdoa {
        let mut g = GccPhat::new(RATE, 1024, 2, vec![(0, 1)]);
        for start in (0..a.len() - 1024).step_by(512) {
            let fa: Vec<f32> = a[start..start + 1024].iter().map(|&v| v as f32).collect();
            let fb: Vec<f32> = b[start..start + 1024].iter().map(|&v| v as f32).collect();
            g.accumulate(&[&fa, &fb]);
        }
        g.tdoas(&[max_s]).unwrap()[0]
    }

    #[test]
    fn recovers_sub_sample_delays_with_the_right_sign() {
        let src = noise(1, 16_000);
        for samples in [-3.3, -1.0, 0.0, 0.25, 1.7, 3.6] {
            let d = samples / f64::from(RATE);
            // b hears it `d` later than a → t_a − t_b = −d.
            let t = run(&src, &delayed(&src, d), 240e-6);
            let err = (t.seconds + d) * f64::from(RATE);
            assert!(
                err.abs() < 0.03,
                "{samples} samples: off by {err:.3} samples"
            );
            assert!(t.coherence > 0.95, "{samples}: coherence {}", t.coherence);
        }
    }

    /// The pi-bot failure, reproduced: noise above the speech band that is
    /// identical on both channels. Without the band limit it wins the vote
    /// for zero lag; with it, the true delay survives.
    #[test]
    fn common_mode_noise_above_the_band_does_not_pull_towards_zero() {
        let src = delayed(&noise(2, 16_000), 0.0);
        let d = 2.5 / f64::from(RATE);
        let common: Vec<f64> = high_pass(&noise(3, 16_000), 4000.0);
        let a: Vec<f64> = src.iter().zip(&common).map(|(s, c)| 0.2 * s + c).collect();
        let b: Vec<f64> = delayed(&src, d)
            .iter()
            .zip(&common)
            .map(|(s, c)| 0.2 * s + c)
            .collect();
        let t = run(&a, &b, 240e-6);
        assert!(((t.seconds + d) * f64::from(RATE)).abs() < 0.1, "{t:?}");
    }

    #[test]
    fn unrelated_channels_score_low_coherence() {
        let t = run(&noise(4, 16_000), &noise(5, 16_000), 240e-6);
        assert!(t.coherence < 0.25, "{t:?}");
    }

    #[test]
    fn nothing_accumulated_means_no_answer_and_reset_clears() {
        let mut g = GccPhat::new(RATE, 1024, 2, vec![(0, 1)]);
        assert!(g.tdoas(&[240e-6]).is_none());
        let f = vec![0.1_f32; 1024];
        g.accumulate(&[&f, &f]);
        assert_eq!(g.frames(), 1);
        g.reset();
        assert!(g.tdoas(&[240e-6]).is_none());
    }

    fn high_pass(x: &[f64], hz: f64) -> Vec<f64> {
        let n = x.len().next_power_of_two();
        let mut planner = RealFftPlanner::<f64>::new();
        let (fwd, inv) = (planner.plan_fft_forward(n), planner.plan_fft_inverse(n));
        let mut buf = vec![0.0; n];
        buf[..x.len()].copy_from_slice(x);
        let mut spec = fwd.make_output_vec();
        fwd.process(&mut buf, &mut spec).unwrap();
        let cut = (hz * n as f64 / f64::from(RATE)) as usize;
        spec[..cut].fill(Complex::new(0.0, 0.0));
        inv.process(&mut spec, &mut buf).unwrap();
        buf[..x.len()].iter().map(|v| v / n as f64).collect()
    }
}
