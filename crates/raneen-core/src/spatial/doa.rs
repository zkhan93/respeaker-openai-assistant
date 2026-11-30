//! From pair delays to a bearing: direction of arrival.
//!
//! A far-field sound is a plane wave with slowness vector `v` (pointing at
//! the source, magnitude `cos(elevation)/c`). Mic `m` hears it at
//! `−pₘ·v`, so a pair's delay is linear in `v`:
//!
//! ```text
//! t_a − t_b = (p_b − p_a) · v
//! ```
//!
//! Six pairs, two unknowns: **weighted least squares**, each pair weighted
//! by how sure its correlation was. Using every pair rather than the two
//! diagonals is what makes one bad pair (a reflection off the robot's own
//! chassis, say) cost a few degrees instead of the answer.
//!
//! The azimuth comes from the direction of `v`. Its *length* is not thrown
//! away: `|v|·c` is the cosine of the elevation, and it is the plausibility
//! check. Above 1 the delays describe a sound faster than sound; near 0
//! there is no horizontal component — either the source is overhead or,
//! far more likely, every pair locked onto zero lag, which is what
//! common-mode electrical noise does. Both are reported as low confidence
//! rather than as a bearing.
//!
//! [`DirectionEstimator`] is the front door: interleaved PCM16 in, an
//! [`Estimate`] out, accumulating over however much audio the caller
//! decides is one estimate (the wake word, or half a second of speech).

use super::gcc_phat::{GccPhat, Tdoa};
use super::geometry::{Geometry, Pair};

/// FFT frame: 64 ms at 16 kHz. Long enough for 200+ in-band bins, short
/// enough that a 1 s wake word gives ~30 frames to average.
pub const FRAME: usize = 1024;
/// Half-overlapping frames, matching the Hann window.
pub const HOP: usize = FRAME / 2;

/// Residual (rms, over pairs) at which consistency halves. Real speech on
/// pi-bot closed to 2–4 µs (§8.1); 10 µs is a third of a sample at 16 kHz.
const RESIDUAL_REF_S: f64 = 10e-6;
/// `|v|·c` above this is a sound faster than sound — not a plane wave.
const MAX_SPEED_RATIO: f64 = 1.15;
/// `|v|·c` below this has too little horizontal component to point
/// anywhere: overhead, or every pair stuck at zero lag.
const MIN_SPEED_RATIO: f64 = 0.3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    /// Degrees in `[0, 360)`, geometry frame less `forward_deg`.
    pub azimuth: f64,
    /// `0..=1`. Consumers should ignore below ~0.3 (protocol/README.md).
    pub confidence: f64,
    /// Degrees above (or below — a planar array cannot tell) the board.
    pub elevation: f64,
    /// Rms disagreement between the pairs and the fitted plane wave.
    pub residual_s: f64,
    /// FFT frames the estimate averaged.
    pub frames: usize,
}

/// Fit a plane wave to the pair delays.
pub fn solve(
    geometry: &Geometry,
    pairs: &[Pair],
    tdoas: &[Tdoa],
    frames: usize,
) -> Option<Estimate> {
    assert_eq!(pairs.len(), tdoas.len());
    // Normal equations for min Σ w (baseline·v − τ)².
    let (mut sxx, mut sxy, mut syy, mut bx, mut by, mut wsum) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    for (p, t) in pairs.iter().zip(tdoas) {
        let w = t.coherence.max(0.0).powi(2);
        let [x, y] = p.baseline;
        sxx += w * x * x;
        sxy += w * x * y;
        syy += w * y * y;
        bx += w * x * t.seconds;
        by += w * y * t.seconds;
        wsum += w;
    }
    let det = sxx * syy - sxy * sxy;
    // No pair agreed with anything, or the agreeing ones are all parallel.
    if wsum <= 0.0 || det <= 1e-12 * (sxx + syy).powi(2) {
        return None;
    }
    let v = [(syy * bx - sxy * by) / det, (sxx * by - sxy * bx) / det];

    let residual_s = (pairs
        .iter()
        .zip(tdoas)
        .map(|(p, t)| {
            let r = p.baseline[0] * v[0] + p.baseline[1] * v[1] - t.seconds;
            t.coherence.max(0.0).powi(2) * r * r
        })
        .sum::<f64>()
        / wsum)
        .sqrt();
    let speed_ratio = v[0].hypot(v[1]) * geometry.speed_of_sound;
    let azimuth = (v[1].atan2(v[0]).to_degrees() - geometry.forward_deg).rem_euclid(360.0);
    let elevation = speed_ratio.min(1.0).acos().to_degrees();

    let coherence = tdoas.iter().map(|t| t.coherence.max(0.0)).sum::<f64>() / tdoas.len() as f64;
    let consistency = 1.0 / (1.0 + (residual_s / RESIDUAL_REF_S).powi(2));
    let plausibility = if speed_ratio > MAX_SPEED_RATIO {
        (MAX_SPEED_RATIO / speed_ratio).powi(4)
    } else if speed_ratio < MIN_SPEED_RATIO {
        speed_ratio / MIN_SPEED_RATIO
    } else {
        1.0
    };
    Some(Estimate {
        // `rem_euclid` can return 360.0 itself for a tiny negative input.
        azimuth: if azimuth >= 360.0 { 0.0 } else { azimuth },
        confidence: (coherence * consistency * plausibility).clamp(0.0, 1.0),
        elevation,
        residual_s,
        frames,
    })
}

/// Streaming direction estimate over interleaved N-channel PCM16.
pub struct DirectionEstimator {
    geometry: Geometry,
    pairs: Vec<Pair>,
    max_delays: Vec<f64>,
    gcc: GccPhat,
    /// Per channel: samples not yet consumed by a full frame.
    pending: Vec<Vec<f32>>,
}

impl DirectionEstimator {
    pub fn new(geometry: Geometry, rate: u32) -> Self {
        let pairs = geometry.pairs();
        let max_delays = pairs.iter().map(|p| geometry.max_delay_s(p)).collect();
        let channels = geometry.channels();
        let gcc = GccPhat::new(
            rate,
            FRAME,
            channels,
            pairs.iter().map(|p| (p.a, p.b)).collect(),
        );
        Self {
            geometry,
            pairs,
            max_delays,
            gcc,
            pending: vec![Vec::with_capacity(2 * FRAME); channels],
        }
    }

    pub fn channels(&self) -> usize {
        self.geometry.channels()
    }

    /// Add interleaved samples. Any length that is a whole number of
    /// sample frames (all channels) — re-blocking to FFT frames is internal.
    pub fn push(&mut self, interleaved: &[i16]) {
        let n = self.channels();
        debug_assert_eq!(interleaved.len() % n, 0, "partial sample frame");
        for frame in interleaved.chunks_exact(n) {
            for (pending, &s) in self.pending.iter_mut().zip(frame) {
                pending.push(f32::from(s) / 32768.0);
            }
        }
        while self.pending[0].len() >= FRAME {
            let views: Vec<&[f32]> = self.pending.iter().map(|p| &p[..FRAME]).collect();
            self.gcc.accumulate(&views);
            for p in &mut self.pending {
                p.drain(..HOP);
            }
        }
    }

    /// The direction over everything pushed since the last reset.
    pub fn estimate(&self) -> Option<Estimate> {
        let tdoas = self.gcc.tdoas(&self.max_delays)?;
        solve(&self.geometry, &self.pairs, &tdoas, self.gcc.frames())
    }

    /// Start a new estimate. Pending samples are dropped too: the next
    /// window should not begin with the tail of the last one.
    pub fn reset(&mut self) {
        self.gcc.reset();
        self.pending.iter_mut().for_each(Vec::clear);
    }
}

#[cfg(test)]
mod tests {
    use super::super::gcc_phat::tests::{delayed, noise, RATE};
    use super::*;
    use crate::spatial::tests::RESPEAKER;

    fn respeaker() -> Geometry {
        Geometry::from_json(RESPEAKER).unwrap()
    }

    /// A plane wave from `azimuth`/`elevation` over `geometry`, interleaved.
    fn plane_wave(geometry: &Geometry, src: &[f64], azimuth: f64, elevation: f64) -> Vec<i16> {
        let az = (azimuth + geometry.forward_deg).to_radians();
        let el = elevation.to_radians();
        let u = [el.cos() * az.cos(), el.cos() * az.sin()];
        let channels: Vec<Vec<f64>> = geometry
            .mics
            .iter()
            .map(|p| delayed(src, -(p[0] * u[0] + p[1] * u[1]) / geometry.speed_of_sound))
            .collect();
        (0..src.len())
            .flat_map(|i| channels.iter().map(move |c| (c[i] * 12_000.0) as i16))
            .collect()
    }

    fn angle_error(a: f64, b: f64) -> f64 {
        (a - b + 180.0).rem_euclid(360.0) - 180.0
    }

    fn estimate(geometry: Geometry, pcm: &[i16]) -> Estimate {
        let mut e = DirectionEstimator::new(geometry, RATE);
        e.push(pcm);
        e.estimate().expect("frames were pushed")
    }

    #[test]
    fn every_bearing_round_trips_in_plane_and_from_above() {
        let src = noise(10, 16_000);
        for elevation in [0.0, 25.0, 50.0] {
            for azimuth in (0..360).step_by(15).map(f64::from) {
                let got = estimate(
                    respeaker(),
                    &plane_wave(&respeaker(), &src, azimuth, elevation),
                );
                let err = angle_error(got.azimuth, azimuth);
                assert!(err.abs() < 1.0, "az {azimuth} el {elevation}: got {got:?}");
                assert!(
                    (got.elevation - elevation).abs() < 4.0,
                    "el {elevation}: {got:?}"
                );
                assert!(got.confidence > 0.7, "az {azimuth} el {elevation}: {got:?}");
            }
        }
    }

    /// `forward_deg` is where the robot's front is in the board's frame;
    /// azimuth 0 must then mean the robot's front, not LED 0.
    #[test]
    fn forward_deg_rotates_the_answer() {
        let mut rotated = respeaker();
        rotated.forward_deg = 90.0;
        let src = noise(11, 16_000);
        let pcm = plane_wave(&rotated, &src, 30.0, 0.0);
        let got = estimate(rotated, &pcm);
        assert!(angle_error(got.azimuth, 30.0).abs() < 1.0, "{got:?}");
    }

    /// Mirrored or rotated channel orders are the mistake a geometry file
    /// invites, and they produce confident wrong answers, not errors. These
    /// angles are not symmetric under either, so a swapped file fails here.
    #[test]
    fn a_wrong_channel_order_gives_a_different_answer() {
        let src = noise(12, 16_000);
        let pcm = plane_wave(&respeaker(), &src, 225.0, 25.0);
        let mut swapped = respeaker();
        swapped.mics.swap(0, 1);
        let wrong = estimate(swapped, &pcm);
        assert!(angle_error(wrong.azimuth, 225.0).abs() > 30.0, "{wrong:?}");
    }

    #[test]
    fn independent_noise_on_every_channel_is_low_confidence() {
        let n = 16_000;
        let channels: Vec<Vec<f64>> = (0..4).map(|c| noise(20 + c, n)).collect();
        let pcm: Vec<i16> = (0..n)
            .flat_map(|i| channels.iter().map(move |c| (c[i] * 12_000.0) as i16))
            .collect();
        let got = estimate(respeaker(), &pcm);
        assert!(got.confidence < 0.3, "{got:?}");
    }

    /// Every channel identical — the electrical-noise case in its purest
    /// form. All pairs agree perfectly, on zero lag, so coherence alone
    /// would call it certain. It has no bearing and must not claim one.
    #[test]
    fn identical_channels_have_no_bearing() {
        let src = noise(30, 16_000);
        let pcm: Vec<i16> = src
            .iter()
            .flat_map(|&s| [(s * 12_000.0) as i16; 4])
            .collect();
        let got = estimate(respeaker(), &pcm);
        assert!(got.confidence < 0.1, "{got:?}");
    }

    #[test]
    fn push_reblocks_any_whole_sample_frame_length() {
        let src = noise(40, 8_000);
        let pcm = plane_wave(&respeaker(), &src, 120.0, 0.0);
        let mut whole = DirectionEstimator::new(respeaker(), RATE);
        whole.push(&pcm);
        let mut dribbled = DirectionEstimator::new(respeaker(), RATE);
        for chunk in pcm.chunks(4 * 37) {
            dribbled.push(chunk);
        }
        assert_eq!(whole.estimate(), dribbled.estimate());
        assert_eq!(whole.estimate().unwrap().frames, (8_000 - FRAME) / HOP + 1);
    }

    #[test]
    fn reset_starts_a_fresh_estimate() {
        let src = noise(41, 16_000);
        let mut e = DirectionEstimator::new(respeaker(), RATE);
        e.push(&plane_wave(&respeaker(), &src, 60.0, 0.0));
        e.reset();
        assert!(e.estimate().is_none());
        e.push(&plane_wave(&respeaker(), &src, 300.0, 0.0));
        assert!(angle_error(e.estimate().unwrap().azimuth, 300.0).abs() < 1.0);
    }

    /// The committed protocol fixtures — speech, the board's measured
    /// noise, 25° elevation — must give their own azimuths. If this fails,
    /// conform.py will too, for the same reason.
    #[test]
    fn protocol_fixtures_give_their_azimuths() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../protocol/fixtures");
        for azimuth in [90.0, 225.0] {
            let path = format!("{dir}/direction-{azimuth}.wav");
            let mut reader = hound::WavReader::open(&path).expect(&path);
            assert_eq!(reader.spec().channels, 4);
            let pcm: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
            let got = estimate(respeaker(), &pcm);
            assert!(
                angle_error(got.azimuth, azimuth).abs() < 3.0,
                "{path}: {got:?}"
            );
            assert!(got.confidence > 0.5, "{path}: {got:?}");
        }
    }
}
