//! The running consumer: spatial audio in, `direction` events out.
//!
//! Its own thread, its own cursor on the spatial bus, its own VAD — the
//! shape the recorder and speaker identification already have, so it
//! costs dictation nothing and a slow FFT can never stall the segmenter.
//!
//! Two things it reports, for two kinds of consumer (DIRECTION-SPEC §4.3):
//!
//! * **`trigger: "hotword"`** — one bearing for the wake word, computed
//!   over the ~1 s of audio ending at the frame the word fired on, when
//!   `hotword_detected` goes by on the event bus. What the LED ring points
//!   at and what a robot turns to.
//! * **`trigger: "voice"`** — every ~0.5 s of speech, a bearing over that
//!   half second, then a `settled` one over the whole stretch when the
//!   speaker stops. What a consumer that *tracks* somebody follows.
//!
//! **The VAD runs on channel 0**, which is the mono stream byte for byte
//! (the shell writes both from one buffer). So "speech" here means what
//! it means to the segmenter, without pairing two buses frame by frame.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::audio;
use crate::bus::audio_bus::{AudioBusReader, Frame};
use crate::bus::event_bus::{Consumer, Event, EventBus};
use crate::pipeline::vad::{SpeechDetector, Transition, VoiceActivityTracker};

use super::doa::{DirectionEstimator, Estimate};
use super::geometry::Geometry;

const POLL: Duration = Duration::from_millis(200);

/// 0.48 s of speech per running estimate: ~14 FFT frames, enough for a
/// stable bearing, short enough to follow somebody walking.
pub const VOICE_FRAMES: usize = 6;
/// ~1 s of history for the wake word. "Alexa" is about 0.6 s and the
/// detector fires a few frames after it ends, so this covers the word and
/// not much of the silence either side.
pub const HOTWORD_FRAMES: usize = 13;
/// Fewer speech frames than this make no settled estimate: one 80 ms
/// frame is a single FFT frame, too few to average anything.
const MIN_FRAMES: usize = 3;
/// How far back the wake word can be looked up: 4 s.
///
/// **The wake-word detector and this thread do not run in step.** Each
/// reads its own cursor at its own pace, so when `hotword_detected` goes
/// by this thread may be a second *past* the word (the detector's model
/// is the slower of the two) or behind it (a separate socket). Measuring
/// "the last second" at that moment measured silence after the word —
/// caught by running the feeder and the core together, when the whole
/// file arrived at once. So the event names its frame, and this keeps
/// enough history to find it.
const HISTORY_FRAMES: usize = 50;
/// How long to wait for the spatial stream to reach the wake word's frame
/// before computing over whatever part of it has arrived.
const CATCH_UP: Duration = Duration::from_millis(500);

/// Seconds since ingest began, for frame `index` (0-based).
fn seconds(index: u64) -> f64 {
    index as f64 * audio::CHUNK_SAMPLES as f64 / audio::SAMPLE_RATE as f64
}

/// The arithmetic of the consumer, without threads or sockets, so the
/// tests can drive it frame by frame.
pub struct DirectionTracker {
    channels: usize,
    vad: VoiceActivityTracker,
    /// The current half second of speech.
    window: DirectionEstimator,
    window_frames: usize,
    window_start: u64,
    /// The whole stretch, for the settled answer.
    stretch: DirectionEstimator,
    stretch_frames: usize,
    stretch_start: u64,
    stretch_end: u64,
    /// The last [`HISTORY_FRAMES`], speech or not, for the wake word.
    recent: VecDeque<(u64, Frame)>,
    scratch: DirectionEstimator,
}

impl DirectionTracker {
    pub fn new(geometry: Geometry, detector: Box<dyn SpeechDetector>, silence: usize) -> Self {
        let rate = audio::SAMPLE_RATE as u32;
        Self {
            channels: geometry.channels(),
            vad: VoiceActivityTracker::new(detector, silence),
            window: DirectionEstimator::new(geometry.clone(), rate),
            window_frames: 0,
            window_start: 0,
            stretch: DirectionEstimator::new(geometry.clone(), rate),
            stretch_frames: 0,
            stretch_start: 0,
            stretch_end: 0,
            recent: VecDeque::with_capacity(HISTORY_FRAMES + 1),
            scratch: DirectionEstimator::new(geometry, rate),
        }
    }

    pub fn detector_name(&self) -> &str {
        self.vad.detector_name()
    }

    /// One spatial frame, `index` in the stream. Returns the `voice`
    /// events it completed.
    pub fn push(&mut self, index: u64, frame: Frame) -> Vec<Event> {
        let mono: Vec<i16> = frame.iter().step_by(self.channels).copied().collect();
        let transition = self.vad.process(&mono);

        let mut out = Vec::new();
        // Speech means the detector called *this* frame speech, not merely
        // that an utterance is open: an utterance stays open through its
        // own closing silence, and a bearing averaged over the room's
        // quiet points at whatever hums in it (§8.2's desk noise).
        if self.vad.is_active() && self.vad.silence_run() == 0 {
            if self.window_frames == 0 {
                self.window_start = index;
            }
            if self.stretch_frames == 0 {
                self.stretch_start = index;
            }
            self.window.push(&frame);
            self.stretch.push(&frame);
            self.window_frames += 1;
            self.stretch_frames += 1;
            self.stretch_end = index;

            if self.window_frames >= VOICE_FRAMES {
                let estimate = self.window.estimate();
                out.extend(estimate.map(|e| event(e, "voice", false, self.window_start, index)));
                self.window.reset();
                self.window_frames = 0;
            }
        }

        if matches!(transition, Some(Transition::Stopped { .. })) {
            if self.stretch_frames >= MIN_FRAMES {
                let estimate = self.stretch.estimate();
                out.extend(
                    estimate.map(|e| event(e, "voice", true, self.stretch_start, self.stretch_end)),
                );
            }
            self.window.reset();
            self.stretch.reset();
            self.window_frames = 0;
            self.stretch_frames = 0;
        }

        self.recent.push_back((index, frame));
        while self.recent.len() > HISTORY_FRAMES {
            self.recent.pop_front();
        }
        out
    }

    /// The newest frame index pushed so far.
    pub fn latest(&self) -> Option<u64> {
        self.recent.back().map(|(index, _)| *index)
    }

    /// The wake word's bearing: the [`HOTWORD_FRAMES`] ending at frame
    /// `fired`, or as many of them as are still (or already) here.
    ///
    /// Every frame in that span, not only the speech ones: the VAD takes
    /// three frames to say "started", which is half of a short wake word.
    /// Loudness does the selecting instead — the cross-spectra are summed
    /// before whitening, so the word outweighs the quiet around it.
    pub fn hotword(&mut self, fired: u64) -> Option<Event> {
        let from = fired.saturating_sub(HOTWORD_FRAMES as u64 - 1);
        let span: Vec<&(u64, Frame)> = self
            .recent
            .iter()
            .filter(|(index, _)| (from..=fired).contains(index))
            .collect();
        let (first, last) = (span.first()?.0, span.last()?.0);
        self.scratch.reset();
        for (_, frame) in &span {
            self.scratch.push(frame);
        }
        let estimate = self.scratch.estimate()?;
        Some(event(estimate, "hotword", true, first, last))
    }
}

/// `first` and `last` are frame indices, inclusive.
fn event(e: Estimate, trigger: &'static str, settled: bool, first: u64, last: u64) -> Event {
    Event::Direction {
        azimuth: e.azimuth,
        confidence: e.confidence,
        trigger,
        settled,
        started_at: seconds(first),
        ended_at: seconds(last + 1),
    }
}

/// Forwards wake words from the event bus to the direction thread.
///
/// A wake word is a `Triggered` whose source is the word's own name.
/// `hotkey` and `vad` are the other two sources, and neither is a word
/// anybody said towards the array.
pub struct HotwordListener {
    signal: Sender<u64>,
}

impl HotwordListener {
    pub fn new(signal: Sender<u64>) -> Self {
        Self { signal }
    }
}

impl Consumer for HotwordListener {
    fn name(&self) -> &str {
        "direction:hotword"
    }

    fn on_event(&mut self, event: &Event) {
        if let Event::Triggered {
            source,
            frame: Some(frame),
        } = event
        {
            if source != "hotkey" && source != "vad" {
                // The receiver is gone only during shutdown.
                let _ = self.signal.send(*frame);
            }
        }
    }
}

/// The thread body.
///
/// A wake word names the mono frame it fired on, and mono frame *n* is
/// spatial frame *n* — pairing by frame count, never by arrival time
/// (§4.1). If this thread has not reached that frame yet it waits for it
/// (up to [`CATCH_UP`]); if it is already past, the frame is in history.
pub fn run(
    cursor: &mut AudioBusReader,
    mut tracker: DirectionTracker,
    events: Arc<EventBus>,
    running: Arc<AtomicBool>,
    hotwords: Receiver<u64>,
) {
    eprintln!(
        "direction: {} / every {:.2}s of speech / wake word over {:.2}s",
        tracker.detector_name(),
        seconds(VOICE_FRAMES as u64),
        seconds(HOTWORD_FRAMES as u64),
    );
    let mut pending: VecDeque<(u64, Instant)> = VecDeque::new();

    while running.load(Ordering::Relaxed) {
        if let Some(frame) = cursor.read(POLL) {
            let index = cursor.position().saturating_sub(1);
            for event in tracker.push(index, frame) {
                events.publish(event);
            }
        }

        pending.extend(hotwords.try_iter().map(|fired| (fired, Instant::now())));
        while let Some(&(fired, since)) = pending.front() {
            let arrived = tracker.latest().is_some_and(|latest| latest >= fired);
            if !arrived && since.elapsed() < CATCH_UP {
                break;
            }
            pending.pop_front();
            match tracker.hotword(fired) {
                Some(event) => events.publish(event),
                // Said rather than silently skipped: it means this thread
                // and the wake-word detector drifted more than the
                // history apart, which live audio should never do.
                None => eprintln!(
                    "direction: no audio for the wake word at frame {fired} \
                     (history ends at {:?})",
                    tracker.latest()
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::tests::RESPEAKER;

    /// Speech on every frame whose channel 0 is loud.
    struct Loud;
    impl SpeechDetector for Loud {
        fn name(&self) -> &str {
            "loud"
        }
        fn speech_probability(&mut self, frame: &[i16]) -> f32 {
            let rms = crate::pipeline::vad::frame_rms(frame);
            if rms > 500.0 {
                1.0
            } else {
                0.0
            }
        }
        fn reset(&mut self) {}
    }

    fn fixture(name: &str) -> Vec<i16> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../protocol/fixtures")
            .join(name);
        let mut reader = hound::WavReader::open(&path).unwrap();
        reader.samples::<i16>().map(Result::unwrap).collect()
    }

    fn frames(pcm: &[i16], channels: usize) -> Vec<Frame> {
        pcm.chunks_exact(audio::CHUNK_SAMPLES * channels)
            .map(|c| Frame::from(c.to_vec().into_boxed_slice()))
            .collect()
    }

    fn tracker() -> DirectionTracker {
        let geometry = Geometry::from_json(RESPEAKER).unwrap();
        DirectionTracker::new(geometry, Box::new(Loud), 8)
    }

    fn angle_error(a: f64, b: f64) -> f64 {
        (a - b + 540.0).rem_euclid(360.0) - 180.0
    }

    #[test]
    fn voice_estimates_follow_speech_and_settle_when_it_stops() {
        for (name, expected) in [("direction-90.wav", 90.0), ("direction-225.wav", 225.0)] {
            let mut tracker = tracker();
            let mut out = Vec::new();
            let pcm = fixture(name);
            // Then a second of silence, so the stretch closes.
            let silence = vec![0i16; audio::CHUNK_SAMPLES * 4 * 13];
            let all: Vec<i16> = pcm.into_iter().chain(silence).collect();
            for (i, frame) in frames(&all, 4).into_iter().enumerate() {
                out.extend(tracker.push(i as u64, frame));
            }
            let running: Vec<_> = out
                .iter()
                .filter(|e| matches!(e, Event::Direction { settled: false, .. }))
                .collect();
            let settled: Vec<_> = out
                .iter()
                .filter(|e| matches!(e, Event::Direction { settled: true, .. }))
                .collect();
            assert!(!running.is_empty(), "{name}: no running estimates");
            assert_eq!(settled.len(), 1, "{name}: one settled per stretch");
            for e in &out {
                let Event::Direction {
                    azimuth,
                    confidence,
                    trigger,
                    started_at,
                    ended_at,
                    ..
                } = e
                else {
                    unreachable!()
                };
                assert_eq!(*trigger, "voice");
                assert!(started_at < ended_at);
                // A running window may land on a quiet syllable; the
                // settled one may not.
                if *confidence > 0.5 {
                    assert!(
                        angle_error(*azimuth, expected).abs() < 10.0,
                        "{name}: {e:?}"
                    );
                }
            }
            let Event::Direction {
                azimuth,
                confidence,
                ..
            } = settled[0]
            else {
                unreachable!()
            };
            assert!(*confidence > 0.5, "{name}: {settled:?}");
            assert!(angle_error(*azimuth, expected).abs() < 5.0, "{name}");
        }
    }

    #[test]
    fn the_wake_word_bearing_is_the_second_ending_where_it_fired() {
        let mut tracker = tracker();
        assert!(tracker.hotword(13).is_none(), "nothing heard yet");
        // Speech runs 0–2.4 s, then silence to 4.4 s. The detector fires
        // just after "alexa", frame 13 (~1.1 s) — but this thread has
        // already read the whole file, as it did when the feeder sent it
        // all at once. The bearing must still be the word's.
        // 50 frames is 4 s — the full history, well past the speech.
        let pcm = fixture("direction-225.wav");
        let frames: Vec<Frame> = frames(&pcm, 4).into_iter().take(HISTORY_FRAMES).collect();
        let count = frames.len() as u64;
        for (i, frame) in frames.into_iter().enumerate() {
            tracker.push(i as u64, frame);
        }
        assert_eq!(tracker.latest(), Some(count - 1));
        let Some(Event::Direction {
            azimuth,
            confidence,
            trigger,
            settled,
            started_at,
            ended_at,
        }) = tracker.hotword(13)
        else {
            panic!("no bearing")
        };
        assert_eq!((trigger, settled), ("hotword", true));
        assert!(angle_error(azimuth, 225.0).abs() < 5.0, "{azimuth}");
        assert!(confidence > 0.5, "{confidence}");
        assert!((started_at - seconds(1)).abs() < 1e-9, "{started_at}");
        assert!((ended_at - seconds(14)).abs() < 1e-9, "{ended_at}");

        // The bug this replaced: "the last second" at that moment is the
        // silence after the speech, and it does not point at the speaker.
        let Some(Event::Direction { confidence, .. }) = tracker.hotword(count - 1) else {
            panic!("no estimate over the tail")
        };
        assert!(confidence < 0.3, "silence scored {confidence}");
    }

    #[test]
    fn a_wake_word_older_than_the_history_has_nothing_to_measure() {
        let mut tracker = tracker();
        let pcm = fixture("direction-225.wav");
        for (i, frame) in frames(&pcm, 4).into_iter().enumerate() {
            tracker.push(i as u64 + 1000, frame);
        }
        assert!(tracker.hotword(13).is_none());
    }

    #[test]
    fn silence_reports_nothing() {
        let mut tracker = tracker();
        let silence = vec![0i16; audio::CHUNK_SAMPLES * 4 * 40];
        for (i, frame) in frames(&silence, 4).into_iter().enumerate() {
            assert!(tracker.push(i as u64, frame).is_empty());
        }
    }

    #[test]
    fn only_wake_words_are_forwarded() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut listener = HotwordListener::new(tx);
        for (source, frame) in [("hotkey", None), ("vad", None), ("alexa", Some(42))] {
            listener.on_event(&Event::Triggered {
                source: source.into(),
                frame,
            });
        }
        listener.on_event(&Event::State {
            pattern: "listen".into(),
        });
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            vec![42],
            "only alexa, at its frame"
        );
    }
}
