//! PCM16 arriving from the host, and the loudness numbers the meter wants.
//!
//! Raneen owns the microphone (ROADMAP AD-16) and writes 16 kHz mono
//! PCM16 down an AF_UNIX socket. So there is no device code here at all —
//! this module is the far side of that socket and nothing else.

/// What the protocol declares in `ready.audio`. Frames are re-blocked to
/// this size because a socket read never lands on a frame boundary.
pub const SAMPLE_RATE: usize = 16_000;
pub const CHUNK_SAMPLES: usize = 1280; // 80 ms
pub const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2;

/// Blocks per frame in a `level` event. Four 20 ms readings per 80 ms
/// frame is what lets the meter track syllables rather than words —
/// see ActivityMeter's `step()` for why they are then drained one at a
/// time rather than applied together.
pub const LEVEL_BLOCKS: usize = 4;

/// Peak and per-block RMS for one frame, as `level` reports them.
///
/// Integers in 0..=32767, matching the Python helper exactly — the Swift
/// side's noise floor (60) and minimum ceiling (900) are calibrated
/// against this scale, so changing the units here would silently
/// recalibrate the meter.
pub fn levels(samples: &[i16]) -> (i32, Vec<i32>) {
    let peak = samples.iter().map(|s| (*s as i32).abs()).max().unwrap_or(0);

    let block = samples.len().div_ceil(LEVEL_BLOCKS).max(1);
    let rms = samples
        .chunks(block)
        .map(|chunk| {
            // f64 accumulator: 1280 squared i16s overflow i32 comfortably
            // and would wrap to a negative RMS.
            let sum: f64 = chunk.iter().map(|s| (*s as f64) * (*s as f64)).sum();
            (sum / chunk.len() as f64).sqrt() as i32
        })
        .collect();

    (peak, rms)
}

/// Re-block an arbitrary byte stream into whole PCM16 frames.
///
/// A socket hands back whatever happens to be in the buffer, so a frame
/// routinely straddles two reads. Dropping the remainder would put a
/// click at every read boundary and lose audio; carrying it is the
/// entire job of this type.
pub struct FrameBuffer {
    carry: Vec<u8>,
    frame_bytes: usize,
}

/// The mono stream: one channel, 80 ms frames.
impl Default for FrameBuffer {
    fn default() -> Self {
        Self::interleaved(1)
    }
}

impl FrameBuffer {
    /// 80 ms frames of `channels` interleaved channels — the spatial
    /// stream, whose frame *n* is the mono stream's frame *n*. Same
    /// re-blocking rule, wider frames (protocol/README.md, "Spatial audio").
    pub fn interleaved(channels: usize) -> Self {
        assert!(channels > 0, "a stream needs at least one channel");
        Self {
            carry: Vec::new(),
            frame_bytes: CHUNK_BYTES * channels,
        }
    }

    /// Feed raw bytes, get back whole frames as i16 samples.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Vec<i16>> {
        self.carry.extend_from_slice(bytes);

        let mut frames = Vec::new();
        while self.carry.len() >= self.frame_bytes {
            // `as_chunks` rather than `chunks_exact(2)`: the compiler can
            // hand back `[u8; 2]` directly and the little-endian decode
            // needs no bounds checks. A frame is a whole number of
            // samples, so the remainder is always empty and is dropped.
            let (pairs, _) = self.carry[..self.frame_bytes].as_chunks::<2>();
            let frame: Vec<i16> = pairs.iter().map(|p| i16::from_le_bytes(*p)).collect();
            self.carry.drain(..self.frame_bytes);
            frames.push(frame);
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_reads_as_zero() {
        let (peak, rms) = levels(&[0i16; CHUNK_SAMPLES]);
        assert_eq!(peak, 0);
        assert_eq!(rms, vec![0; LEVEL_BLOCKS]);
    }

    #[test]
    fn full_scale_does_not_overflow() {
        // The case that wraps to negative with an i32 accumulator.
        let (peak, rms) = levels(&[i16::MAX; CHUNK_SAMPLES]);
        assert_eq!(peak, 32767);
        assert!(rms.iter().all(|v| *v > 32_000), "rms wrapped: {rms:?}");
    }

    #[test]
    fn frames_reassemble_across_split_reads() {
        let mut buf = FrameBuffer::default();
        let bytes = vec![0u8; CHUNK_BYTES * 2];

        // Deliberately unaligned: 3 bytes is half a sample plus one.
        assert!(buf.push(&bytes[..3]).is_empty());
        let frames = buf.push(&bytes[3..]);
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|f| f.len() == CHUNK_SAMPLES));
    }

    #[test]
    fn interleaved_frames_are_80_ms_of_every_channel() {
        // Four channels: one frame is 1280 sample frames, 5120 samples,
        // so frame n here lines up with frame n of the mono stream.
        let mut buf = FrameBuffer::interleaved(4);
        let bytes = vec![0u8; CHUNK_BYTES * 4 * 2 + 7];
        let frames = buf.push(&bytes);
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|f| f.len() == CHUNK_SAMPLES * 4));
        assert!(buf.push(&[]).is_empty(), "the 7-byte tail is carried");
    }
}
