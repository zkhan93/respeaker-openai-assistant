//! The mic array, as the shell describes it.
//!
//! **Data, not knowledge.** Mic positions belong to the board *and how it is
//! mounted* — the same HAT turned 90° on a robot is a different array — so
//! the core never names a board. The shell passes a JSON file
//! (`--mic-geometry`); this parses it and derives what the DSP needs: the
//! mic pairs, their baselines, and the largest delay each pair can see.
//!
//! ```json
//! {"id": "respeaker-4mic",
//!  "mics": [[-0.02874, 0.02874], [0.02874, 0.02874], [0.02874, -0.02874], [-0.02874, -0.02874]],
//!  "forward_deg": 0, "speed_of_sound": 343.0}
//! ```
//!
//! `mics` are metres in the board's plane, **in channel order**. Unknown keys
//! are ignored, so a file can carry its own `notes`. See protocol/README.md,
//! "Spatial audio", and docs/DIRECTION-SPEC.md §8.1 for how the ReSpeaker
//! numbers were measured.

use serde_json::Value;

/// Two mics closer than this are one mic described twice — a typo in the
/// file, and a pair with no baseline would divide by zero downstream.
const MIN_SPACING_M: f64 = 0.001;

/// An array larger than this is almost certainly centimetres or
/// millimetres written as metres; the delays it implies would be absurd.
const MAX_SPAN_M: f64 = 2.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Geometry {
    pub id: String,
    /// Metres, `[x, y]`, in channel order.
    pub mics: Vec<[f64; 2]>,
    /// Where "forward" is in the file's frame. Azimuth 0 means forward.
    pub forward_deg: f64,
    pub speed_of_sound: f64,
}

/// One mic pair and what its baseline can measure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pair {
    pub a: usize,
    pub b: usize,
    /// `mics[b] - mics[a]`, metres. A plane wave with slowness vector `v`
    /// reaches `a` later than `b` by `baseline · v` seconds.
    pub baseline: [f64; 2],
    pub distance: f64,
}

impl Geometry {
    pub fn from_json(text: &str) -> Result<Self, String> {
        let value: Value =
            serde_json::from_str(text).map_err(|e| format!("mic geometry is not JSON: {e}"))?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("unnamed")
            .to_string();
        let mics = value
            .get("mics")
            .and_then(Value::as_array)
            .ok_or("mic geometry needs \"mics\": [[x, y], …] in metres")?
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let xy = m
                    .as_array()
                    .filter(|xy| xy.len() == 2)
                    .and_then(|xy| Some([xy[0].as_f64()?, xy[1].as_f64()?]));
                match xy {
                    Some(p) if p.iter().all(|v| v.is_finite()) => Ok(p),
                    _ => Err(format!("mic {i} must be [x, y] in metres, got {m}")),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let forward_deg = number(&value, "forward_deg", 0.0)?;
        let speed_of_sound = number(&value, "speed_of_sound", 343.0)?;

        if mics.len() < 2 {
            return Err(format!(
                "mic geometry needs at least 2 mics for direction, got {}",
                mics.len()
            ));
        }
        if !(100.0..=2000.0).contains(&speed_of_sound) {
            return Err(format!(
                "speed_of_sound {speed_of_sound} m/s is not plausible"
            ));
        }
        let geometry = Self {
            id,
            mics,
            forward_deg,
            speed_of_sound,
        };
        for pair in geometry.pairs() {
            if pair.distance < MIN_SPACING_M {
                return Err(format!(
                    "mics {} and {} are at the same place — a duplicated entry?",
                    pair.a, pair.b
                ));
            }
            if pair.distance > MAX_SPAN_M {
                return Err(format!(
                    "mics {} and {} are {:.1} m apart — positions must be metres, not cm or mm",
                    pair.a, pair.b, pair.distance
                ));
            }
        }
        if geometry.is_collinear() {
            // A line of mics cannot tell a sound in front from its mirror
            // image behind. Refused rather than answered half-right.
            return Err("mics are all on one line: azimuth would be ambiguous front/back".into());
        }
        Ok(geometry)
    }

    pub fn channels(&self) -> usize {
        self.mics.len()
    }

    /// Every unordered pair, `a < b`. Six for a four-mic array.
    pub fn pairs(&self) -> Vec<Pair> {
        let mut pairs = Vec::new();
        for a in 0..self.mics.len() {
            for b in a + 1..self.mics.len() {
                let baseline = [
                    self.mics[b][0] - self.mics[a][0],
                    self.mics[b][1] - self.mics[a][1],
                ];
                let distance = baseline[0].hypot(baseline[1]);
                pairs.push(Pair {
                    a,
                    b,
                    baseline,
                    distance,
                });
            }
        }
        pairs
    }

    /// The largest delay a pair can observe: sound travelling along its
    /// baseline. Anything beyond it is not a sound arriving, so the
    /// correlation search never looks there.
    pub fn max_delay_s(&self, pair: &Pair) -> f64 {
        pair.distance / self.speed_of_sound
    }

    fn is_collinear(&self) -> bool {
        let pairs = self.pairs();
        let longest = pairs
            .iter()
            .max_by(|x, y| x.distance.total_cmp(&y.distance))
            .expect("at least one pair");
        // Area of the triangle each mic makes with the longest baseline,
        // relative to that baseline: zero for every mic means one line.
        let [ax, ay] = self.mics[longest.a];
        let [dx, dy] = longest.baseline;
        self.mics
            .iter()
            .all(|&[x, y]| ((x - ax) * dy - (y - ay) * dx).abs() / longest.distance < MIN_SPACING_M)
    }
}

fn number(value: &Value, key: &str, default: f64) -> Result<f64, String> {
    match value.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| format!("{key} must be a number, got {v}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::tests::RESPEAKER;

    #[test]
    fn parses_the_measured_respeaker_file() {
        let g = Geometry::from_json(RESPEAKER).unwrap();
        assert_eq!(g.id, "respeaker-4mic");
        assert_eq!(g.channels(), 4);
        assert_eq!(g.forward_deg, 0.0);
        assert_eq!(g.speed_of_sound, 343.0);
        // ch0 at 225°, ch1 at 315° — the order the tap test measured
        // (tools/mic-tap-test.py; §8.1 had it mirrored).
        assert!(g.mics[0][0] < 0.0 && g.mics[0][1] < 0.0);
        assert!(g.mics[1][0] > 0.0 && g.mics[1][1] < 0.0);
    }

    #[test]
    fn four_mics_make_six_pairs_with_the_diagonals_longest() {
        let g = Geometry::from_json(RESPEAKER).unwrap();
        let pairs = g.pairs();
        assert_eq!(pairs.len(), 6);
        let diagonals: Vec<_> = pairs.iter().filter(|p| p.distance > 0.07).collect();
        assert_eq!(diagonals.len(), 2, "0-2 and 1-3 cross the square");
        for p in &diagonals {
            assert!((p.distance - 0.0813).abs() < 0.0002, "{p:?}");
            // 81.3 mm at 343 m/s: 237 µs, ~3.8 samples at 16 kHz.
            assert!((g.max_delay_s(p) - 237e-6).abs() < 1e-6);
        }
    }

    #[test]
    fn defaults_apply_and_unknown_keys_are_ignored() {
        let g =
            Geometry::from_json(r#"{"mics": [[0,0],[0.05,0],[0,0.05]], "notes": "x"}"#).unwrap();
        assert_eq!(
            (g.id.as_str(), g.forward_deg, g.speed_of_sound),
            ("unnamed", 0.0, 343.0)
        );
    }

    #[test]
    fn refuses_what_would_give_wrong_answers_quietly() {
        for (bad, why) in [
            (r#"{"mics": [[0, 0]]}"#, "at least 2"),
            (r#"{"mics": [[0, 0], [0, 0], [0.05, 0.05]]}"#, "same place"),
            (r#"{"mics": [[0, 0], [5.0, 0], [0, 5.0]]}"#, "not cm or mm"),
            (r#"{"mics": [[0, 0], [0.05, 0], [0.10, 0]]}"#, "one line"),
            (r#"{"mics": [[0, 0], [0.05]]}"#, "[x, y]"),
            (
                r#"{"mics": [[0, 0], [0.05, 0], [0, 0.05]], "speed_of_sound": 0}"#,
                "plausible",
            ),
            (
                r#"{"mics": [[0, 0], [0.05, 0], [0, 0.05]], "forward_deg": "x"}"#,
                "number",
            ),
            (r#"{"id": "no mics"}"#, "needs \"mics\""),
            ("not json", "not JSON"),
        ] {
            let err = Geometry::from_json(bad).unwrap_err();
            assert!(err.contains(why), "{bad} → {err}");
        }
    }
}
