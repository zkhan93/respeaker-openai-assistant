//! Microphone in, earcons out — all through GStreamer.
//!
//! AD-16: the shell owns devices; the core takes bytes. GStreamer does the
//! conversion and resampling to the contract format (PCM16 · 16 kHz · mono)
//! inside the pipeline, so what reaches `Framer` is already the core's format
//! and the shell's only job is to cut it into 1280-sample frames.

use crate::helper::AudioSocket;
use gst::prelude::*;
use std::sync::{Arc, Mutex};

/// Fixed by the contract, not negotiated (protocol/README.md, "Audio").
pub const SAMPLE_RATE: i32 = 16_000;
pub const FRAME_SAMPLES: usize = 1280;
pub const FRAME_BYTES: usize = FRAME_SAMPLES * 2;

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

/// Cuts an arbitrary run of PCM16 bytes into whole 80 ms frames. GStreamer
/// hands over buffers of whatever size the source produced (10 ms, 21.3 ms,
/// …); the core reads exactly `FRAME_BYTES` at a time and a short frame would
/// shift every sample after it.
#[derive(Default)]
pub struct Framer {
    pending: Vec<u8>,
}

impl Framer {
    pub fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        self.pending.extend_from_slice(bytes);
        let whole = self.pending.len() / FRAME_BYTES * FRAME_BYTES;
        for frame in self.pending[..whole].as_chunks::<FRAME_BYTES>().0 {
            emit(frame);
        }
        self.pending.drain(..whole);
    }

    /// Pad what is left to a whole frame with silence and emit it. A closed
    /// microphone *is* silence, so this invents nothing.
    pub fn flush(&mut self, mut emit: impl FnMut(&[u8])) {
        if !self.pending.is_empty() {
            self.pending.resize(FRAME_BYTES, 0);
            emit(&self.pending);
            self.pending.clear();
        }
    }
}

/// Silent frames written after the microphone closes: the core's silence
/// threshold plus a margin. Port of the Mac's `SilenceTail` (AD-23, amended):
/// a consumer decides speech has ended by *seeing* silence, and a device closed
/// on the core's `disarmed` shows it none — so speaker identification never
/// settled and "add a person" never completed.
pub fn silence_tail(silence_frames: u32) -> Vec<u8> {
    vec![0u8; (silence_frames as usize + 2) * FRAME_BYTES]
}

// ---------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct InputDevice {
    pub name: String,
    device: gst::Device,
}

/// Microphones GStreamer can see, PipeWire's first (its provider hides the
/// PulseAudio duplicates).
pub fn input_devices() -> Vec<InputDevice> {
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Audio/Source"), None);
    if monitor.start().is_err() {
        return Vec::new();
    }
    let devices = monitor
        .devices()
        .into_iter()
        // Monitors of output sinks show up as sources too; they record what
        // the speakers play, which is never what someone dictating wants.
        .filter(|d| {
            !d.properties()
                .and_then(|p| p.get::<String>("device.class").ok())
                .is_some_and(|c| c == "monitor")
        })
        .map(|device| InputDevice {
            name: device.display_name().to_string(),
            device,
        })
        .collect();
    monitor.stop();
    devices
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// An open microphone, writing frames to the audio socket until dropped.
pub struct Capture {
    pipeline: gst::Pipeline,
    framer: Arc<Mutex<Framer>>,
    socket: Arc<AudioSocket>,
    silence_frames: u32,
}

impl Capture {
    /// Open `device_name` (empty: the system default) and start streaming.
    /// `on_error` is called on the GTK thread if the device fails later —
    /// unplugged, taken exclusively, or denied.
    pub fn open(
        device_name: &str,
        socket: Arc<AudioSocket>,
        silence_frames: u32,
        on_error: impl Fn(String) + 'static,
    ) -> Result<Capture, String> {
        let source = if device_name.is_empty() {
            None
        } else {
            input_devices()
                .into_iter()
                .find(|d| d.name == device_name)
                .and_then(|d| d.device.create_element(None).ok())
        };
        // A remembered device that is not plugged in falls back to the
        // default rather than failing: dictating through the laptop mic beats
        // not dictating, and the window says which one is live.
        let source = match source {
            Some(element) => element,
            None => gst::ElementFactory::make("pipewiresrc")
                .build()
                .or_else(|_| gst::ElementFactory::make("autoaudiosrc").build())
                .map_err(|e| format!("no audio source available: {e}"))?,
        };
        let convert = make("audioconvert")?;
        let resample = make("audioresample")?;
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("rate", SAMPLE_RATE)
            .field("channels", 1i32)
            .field("layout", "interleaved")
            .build();
        let sink = gst_app::AppSink::builder().caps(&caps).sync(false).build();

        let pipeline = gst::Pipeline::with_name("raneen-capture");
        pipeline
            .add_many([&source, &convert, &resample, sink.upcast_ref()])
            .map_err(|e| e.to_string())?;
        gst::Element::link_many([&source, &convert, &resample, sink.upcast_ref()])
            .map_err(|e| format!("cannot convert the microphone to 16 kHz mono: {e}"))?;

        let framer = Arc::new(Mutex::new(Framer::default()));
        let (f, s) = (framer.clone(), socket.clone());
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(buffer) = sample.buffer() {
                        if let Ok(map) = buffer.map_readable() {
                            f.lock().unwrap().push(map.as_slice(), |frame| {
                                s.send(frame);
                            });
                        }
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        let bus = pipeline.bus().expect("a pipeline has a bus");
        let weak = pipeline.downgrade();
        gtk::glib::spawn_future_local(async move {
            use futures_util::StreamExt;
            let mut messages = bus.stream();
            while let Some(message) = messages.next().await {
                if let gst::MessageView::Error(err) = message.view() {
                    if weak.upgrade().is_some() {
                        on_error(err.error().to_string());
                    }
                    break;
                }
            }
        });

        pipeline
            .set_state(gst::State::Playing)
            .map_err(|_| "the microphone could not be opened".to_string())?;
        Ok(Capture {
            pipeline,
            framer,
            socket,
            silence_frames,
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        let socket = &self.socket;
        self.framer.lock().unwrap().flush(|frame| {
            socket.send(frame);
        });
        socket.send(&silence_tail(self.silence_frames));
    }
}

fn make(factory: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|_| format!("the GStreamer element `{factory}` is missing"))
}

// ---------------------------------------------------------------------------
// Earcons
// ---------------------------------------------------------------------------

/// The Mac's earcons, tone for tone (`Earcons.swift`): a rising fifth for
/// "on", falling for "off", a low repeated tone for an error. Pitched above
/// speech and kept short, because under hold-to-talk they play into a live
/// microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Earcon {
    Rising,
    Falling,
    Error,
}

impl Earcon {
    /// Which indicator patterns make a sound: the arming layer plus errors.
    /// `listen`/`think`/`off` cycle once per utterance, so sounding them would
    /// beep after every sentence.
    pub fn for_pattern(pattern: &str) -> Option<Earcon> {
        match pattern {
            "armed" => Some(Earcon::Rising),
            "disarmed" => Some(Earcon::Falling),
            "error" => Some(Earcon::Error),
            _ => None,
        }
    }

    fn tones(self) -> (&'static [f64], f64) {
        match self {
            Earcon::Rising => (&[880.0, 1320.0], 0.055),
            Earcon::Falling => (&[1320.0, 880.0], 0.055),
            Earcon::Error => (&[320.0, 320.0], 0.07),
        }
    }

    /// Mono f32 at `rate`. Raised-cosine fades at each end of each tone are
    /// not optional: a sine starting at full amplitude is a step, and the
    /// click is louder than the tone.
    pub fn render(self, rate: u32, volume: f64) -> Vec<f32> {
        let (freqs, tone_seconds) = self.tones();
        let per_tone = ((rate as f64 * tone_seconds) as usize).max(1);
        let fade = ((rate as f64 * 0.006) as usize).max(1);
        let peak = volume.clamp(0.0, 1.0);
        let mut out = Vec::with_capacity(per_tone * freqs.len());
        for &freq in freqs {
            for i in 0..per_tone {
                let envelope = if i < fade {
                    0.5 - 0.5 * (std::f64::consts::PI * i as f64 / fade as f64).cos()
                } else if i > per_tone - fade {
                    0.5 - 0.5 * (std::f64::consts::PI * (per_tone - i) as f64 / fade as f64).cos()
                } else {
                    1.0
                };
                let sample = (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin();
                out.push((sample * envelope * peak) as f32);
            }
        }
        out
    }

    /// Play on the default output. A pipeline per sound: they are rare and
    /// short, and building one fresh means a changed default output (headset
    /// plugged in) is simply used — the bug the Mac's engine rebuild exists for.
    pub fn play(self, volume: f64) {
        const RATE: u32 = 48_000;
        let samples = self.render(RATE, volume);
        let result = (|| -> Option<()> {
            let caps = gst::Caps::builder("audio/x-raw")
                .field("format", "F32LE")
                .field("rate", RATE as i32)
                .field("channels", 1i32)
                .field("layout", "interleaved")
                .build();
            let src = gst_app::AppSrc::builder()
                .caps(&caps)
                .format(gst::Format::Time)
                .build();
            let convert = gst::ElementFactory::make("audioconvert").build().ok()?;
            let sink = gst::ElementFactory::make("autoaudiosink").build().ok()?;
            let pipeline = gst::Pipeline::new();
            pipeline
                .add_many([src.upcast_ref(), &convert, &sink])
                .ok()?;
            gst::Element::link_many([src.upcast_ref(), &convert, &sink]).ok()?;
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            src.push_buffer(gst::Buffer::from_mut_slice(bytes)).ok()?;
            src.end_of_stream().ok()?;
            pipeline.set_state(gst::State::Playing).ok()?;
            let bus = pipeline.bus()?;
            gtk::glib::spawn_future_local(async move {
                use futures_util::StreamExt;
                let mut messages = bus.stream();
                while let Some(message) = messages.next().await {
                    if matches!(
                        message.view(),
                        gst::MessageView::Eos(_) | gst::MessageView::Error(_)
                    ) {
                        break;
                    }
                }
                let _ = pipeline.set_state(gst::State::Null);
            });
            Some(())
        })();
        if result.is_none() {
            eprintln!("raneen: could not play the {self:?} earcon");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framer_emits_only_whole_frames_and_keeps_the_rest() {
        let mut framer = Framer::default();
        let mut frames = Vec::new();
        framer.push(&vec![1u8; FRAME_BYTES + 100], |f| frames.push(f.to_vec()));
        assert_eq!(frames.len(), 1);
        framer.push(&vec![2u8; FRAME_BYTES - 100], |f| frames.push(f.to_vec()));
        assert_eq!(frames.len(), 2);
        assert!(frames[1][..100].iter().all(|&b| b == 1));
        assert!(frames[1][100..].iter().all(|&b| b == 2));
        let mut flushed = 0;
        framer.flush(|_| flushed += 1);
        assert_eq!(flushed, 0, "nothing left over, nothing invented");
    }

    #[test]
    fn flush_pads_the_remainder_with_silence() {
        let mut framer = Framer::default();
        framer.push(&[7u8; 10], |_| panic!("not a whole frame yet"));
        let mut out = Vec::new();
        framer.flush(|f| out = f.to_vec());
        assert_eq!(out.len(), FRAME_BYTES);
        assert!(out[..10].iter().all(|&b| b == 7) && out[10..].iter().all(|&b| b == 0));
    }

    #[test]
    fn the_silence_tail_outlasts_the_core_threshold() {
        assert_eq!(silence_tail(8).len(), 10 * FRAME_BYTES);
    }

    #[test]
    fn earcons_start_and_end_at_silence() {
        for earcon in [Earcon::Rising, Earcon::Falling, Earcon::Error] {
            let samples = earcon.render(48_000, 1.0);
            assert!(samples[0].abs() < 1e-6, "{earcon:?} starts with a click");
            assert!(
                samples.last().unwrap().abs() < 0.01,
                "{earcon:?} ends with a click"
            );
            assert!(samples.iter().all(|s| s.abs() <= 1.0));
        }
    }

    #[test]
    fn only_the_arming_layer_and_errors_make_a_sound() {
        assert_eq!(Earcon::for_pattern("armed"), Some(Earcon::Rising));
        assert_eq!(Earcon::for_pattern("think"), None);
        assert_eq!(Earcon::for_pattern("off"), None);
    }
}
