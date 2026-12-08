//! `serve` — the protocol loop, built on the two buses.
//!
//! ## The shape, and why it is this shape
//!
//! ```text
//!   socket ──> AudioBus ──┬──> level cursor    ──> protocol `level`
//!                         ├──> segment cursor  ──> Stt ──> EventBus
//!                         └──> (recorder cursor, when it exists)
//!
//!   spatial socket ──> AudioBus (N channels) ──> direction cursor ──> EventBus
//!                      (only with --spatial-socket; the mono path above
//!                       is identical either way)
//!
//!   EventBus ──┬──> ProtocolConsumer   (stdout JSON — the host)
//!              ├──> (DiskRecorder      — always-on logging)
//!              └──> (ZmqBroadcaster    — the Pi's external consumers)
//! ```
//!
//! Nothing above is dictation-specific. **Always-on and hotkey are the
//! same pipeline with a different trigger** (AD-7, AD-12): a trigger is
//! only something that decides when a segment opens and closes. Adding
//! disk logging adds a *consumer*, not a mode. That is the property the
//! spike had to grow before it could claim to be a core.
//!
//! Three trigger modes (AD-12), one loop. `--trigger hold|vad|toggle`
//! changes only *whose boundary counts*: the host's arm/disarm, or the
//! VAD's speech/silence edges. The detector runs in every mode, because
//! the indicator wants to know you are speaking even when your key is
//! what decides the turn.
//!
//! `wake_word` is the missing fourth. It is the same shape as `vad` and
//! waits only on a Rust wake-word detector.
//!
//! ## The segmenter does not own audio any more
//!
//! It used to buffer the turn itself and call `transcribe()` inline. Now
//! it pushes frames at an [`Stt`] and signals boundaries; the engine owns
//! the buffer and answers through a sink, on its own thread. Two things
//! fall out of that:
//!
//! * A decode no longer blocks the VAD, the trigger logic, or the next
//!   turn. That was survivable at 0.28 s locally and is not survivable
//!   against a network round trip — and the Pi has no local model.
//! * A streaming engine slots in without the segmenter noticing, because
//!   `push`/`end_turn` is already the shape a WebSocket wants.

use std::io::{BufRead, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::audio::{self, FrameBuffer};
use crate::broadcast::publisher::{ZmqEvents, ZmqPublisher};
use crate::broadcast::recorder;
use crate::bus::audio_bus::{AudioBus, AudioBusReader, Frame};
use crate::bus::event_bus::{Consumer, Event, EventBus};
use crate::commands::service::CommandService;
use crate::commands::Outcome;
use crate::hotword::WakeWordTracker;
use crate::pipeline::vad::{Transition, VoiceActivityTracker};
use crate::pipeline::{Policy, TriggerMode};
use crate::protocol::EventWriter;
use crate::spatial::consumer::{DirectionTracker, HotwordListener};
use crate::spatial::geometry::Geometry;
use crate::stt::{self, Stt, SttSpec, TranscriptSink, Transcription, TurnId};

/// How long a cursor waits before looping to re-check shutdown.
const POLL: Duration = Duration::from_millis(200);

/// Writes protocol events to stdout. The first `Consumer`, and the proof
/// that the trait is the right shape — a disk recorder is the same
/// thing with a different body.
struct ProtocolConsumer {
    writer: Arc<EventWriter>,
}

impl Consumer for ProtocolConsumer {
    fn name(&self) -> &str {
        "protocol"
    }

    fn on_event(&mut self, event: &Event) {
        match event {
            Event::State { pattern } => self.writer.state(pattern),
            Event::Partial { text } => self.writer.partial(text),
            Event::Transcript { text, .. } => self.writer.transcript(text),
            Event::TranscriptionFailed { message, seconds } => {
                // The duration goes in the message rather than being
                // dropped: "failed" without it cannot say whether a word
                // or a paragraph was lost (AD-14).
                self.writer
                    .error(&format!("{message} ({seconds:.1}s of speech lost)"));
            }
            Event::Speakers { profiles } => self.writer.speakers(profiles),
            Event::SpeakerIdentified {
                speaker,
                name,
                score,
                settled,
                started_at,
                ended_at,
            } => self.writer.speaker(
                speaker,
                name.as_deref(),
                *score,
                *settled,
                *started_at,
                *ended_at,
            ),
            Event::Direction {
                azimuth,
                confidence,
                trigger,
                settled,
                started_at,
                ended_at,
            } => self.writer.direction(
                *azimuth,
                *confidence,
                trigger,
                *settled,
                *started_at,
                *ended_at,
            ),
            Event::Command {
                name,
                slots,
                text,
                via,
                shape,
                trial,
            } => self.writer.command(name, slots, text, via, shape, *trial),
            Event::CommandUnmatched {
                text,
                reason,
                detail,
                shape,
                trial,
            } => self
                .writer
                .command_unmatched(text, reason, detail, shape, *trial),
            // Not in the protocol. A consumer ignoring an event it has no
            // use for is normal; the bus does not need to know who wants
            // what.
            Event::Triggered { .. } | Event::VoiceActivity { .. } => {}
        }
    }
}

/// Whether a turn is open, and where its audio starts.
///
/// The samples themselves are *not* here — they live in the AudioBus and
/// in whichever engine is collecting. That is the difference between this
/// and the pre-bus version: audio is no longer owned by whoever happened
/// to be recording it, so a second consumer can have it too.
#[derive(Default)]
struct Turn {
    armed: bool,
    /// Whether the segmenter has actually opened a segment for the
    /// current turn.
    ///
    /// Read by two parties. `disarm` uses it to know whether anybody is
    /// going to publish the closing states — arm and disarm inside one
    /// poll interval leaves the segmenter having never noticed, and
    /// without this the host is left showing `armed` forever. The sink
    /// uses it to decide whether a finished decode should close the
    /// indicator at all.
    collecting: bool,
    /// Bumped on every arm/disarm so a segment in flight can tell it has
    /// been superseded. AD-11's `drop_stale`. A command turn bumps it too,
    /// so its id is its own and the sink can recognise its result.
    generation: u64,
    /// The host asked for a command turn now (`try`). Taken by the
    /// segmenter the next time nothing is collecting.
    try_pending: bool,
    /// The most recent command turn's id and whether it is a trial. The
    /// sink routes a result with this id to the matcher instead of
    /// publishing it as a transcript (AD-26).
    command: Option<(TurnId, bool)>,
}

/// A command turn's transcript, on its way to the matcher.
struct CommandJob {
    text: String,
    trial: bool,
}

/// Command turns: how long to wait, and when they end.
///
/// **Their own boundary, not the trigger's.** A command turn is opened by
/// the command word or `try` in any trigger mode — under `hold` nobody
/// will release a key to close it — so it always closes on silence, on
/// its own counter rather than the tracker's edge, whose threshold the
/// trigger mode chose for dictation.
const COMMAND_SILENCE_FRAMES: usize = 12; // 960 ms: a breath, not a thought
const COMMAND_WAIT_FRAMES: usize = 50; // 4 s to start speaking
const COMMAND_MAX_FRAMES: usize = 125; // 10 s: commands are short
/// Speech frames needed before a command turn counts as started, and the
/// grace after opening during which speech does not count — the tail of
/// the wake word itself is still in the detector when the turn opens.
const COMMAND_SPEECH_FRAMES: usize = 3;
const COMMAND_GRACE_FRAMES: usize = 4;

/// Turns engine results into protocol events.
///
/// This is where transcription re-joins the pipeline after leaving the
/// segment thread. It runs on whatever thread the engine finished on, so
/// everything it touches is shared state behind a lock.
struct EventSink {
    events: Arc<EventBus>,
    turn: Arc<Mutex<Turn>>,
    policy: Policy,
    /// To the command thread, when commands are on.
    commands: Option<std::sync::mpsc::Sender<CommandJob>>,
}

impl TranscriptSink for EventSink {
    fn partial(&self, _turn: TurnId, text: &str) {
        // Deliberately not gated on confidence or markers: a partial is
        // provisional by definition and will be replaced. Filtering it
        // would make live text stutter for no benefit, since the final
        // gets the full check.
        self.events.publish(Event::Partial {
            text: text.to_string(),
        });
    }

    fn complete(&self, turn: TurnId, result: Result<Transcription, String>, seconds: f32) {
        let (generation, collecting, command) = {
            let state = self.turn.lock().unwrap_or_else(|e| e.into_inner());
            (state.generation, state.collecting, state.command)
        };

        // A command turn's text goes to the matcher and nowhere else — in
        // particular not into a `transcript`, which a dictation host types.
        if let (Some((id, trial)), Some(commands)) = (command, &self.commands) {
            if id == turn {
                match result {
                    Ok(decoded) if decoded.is_speech(self.policy.min_confidence) => {
                        let job = CommandJob {
                            text: decoded.text,
                            trial,
                        };
                        // The command thread publishes the closing state
                        // after the result, so the indicator closes on the
                        // answer rather than before it.
                        if commands.send(job).is_ok() {
                            return;
                        }
                    }
                    Ok(decoded) => self.events.publish(Event::CommandUnmatched {
                        text: decoded.text,
                        reason: "no_speech",
                        detail: "nothing was said".into(),
                        shape: String::new(),
                        trial,
                    }),
                    Err(message) => self
                        .events
                        .publish(Event::TranscriptionFailed { message, seconds }),
                }
                if !collecting {
                    self.events.publish(Event::State {
                        pattern: self.policy.mode.idle_pattern().into(),
                    });
                }
                return;
            }
        }

        let stale = generation != turn;
        if stale {
            eprintln!("segment finished after a newer turn began (gen {turn} -> {generation})");
        }

        // AD-11's warning, restated: under a hotkey the next trigger is
        // the next sentence, so dropping on staleness would lose it.
        // Dictation therefore sets `drop_stale = false`; a turn-based
        // assistant wants the opposite.
        if !(stale && self.policy.drop_stale) {
            match result {
                Ok(decoded) if decoded.is_speech(self.policy.min_confidence) => {
                    self.events.publish(Event::Transcript {
                        text: decoded.text,
                        seconds,
                    });
                }
                // Rejected, and *said so* rather than dropped in silence.
                // This is the one place where discarding text is correct,
                // so it is also the one place where a log line is the only
                // way to tell a working filter from a broken microphone.
                Ok(decoded) if !decoded.text.is_empty() => eprintln!(
                    "rejected {seconds:.1}s as non-speech (confidence {}): {:?}",
                    decoded
                        .confidence
                        .map(|c| format!("{c:.2}"))
                        .unwrap_or_else(|| "n/a".into()),
                    decoded.text
                ),
                Ok(_) => {}
                Err(message) => {
                    self.events
                        .publish(Event::TranscriptionFailed { message, seconds });
                }
            }
        }

        // Close the indicator only when nobody is collecting.
        //
        // One rule covering three cases that used to need their own
        // handling: a normal close (nobody collecting — close it), a
        // length-forced cut that rolled into a continuation (still
        // collecting — the user never stopped talking, so saying they did
        // would be a lie), and a stale result arriving while a newer turn
        // is live (that turn already published `listen`).
        if !collecting {
            self.events.publish(Event::State {
                pattern: self.policy.mode.idle_pattern().into(),
            });
        }
    }
}

/// Every channel of a mic array, on a second socket (DIRECTION-SPEC §4.1).
pub struct SpatialInput {
    pub socket: PathBuf,
    pub geometry: Geometry,
}

pub fn run(
    spec: &SttSpec,
    socket_path: &Path,
    policy: Policy,
    zmq_endpoint: Option<&str>,
    spatial: Option<SpatialInput>,
    commands: Option<Arc<CommandService>>,
) -> Result<(), String> {
    let writer = Arc::new(EventWriter::new());

    let events = Arc::new(EventBus::new());
    events.subscribe(Box::new(ProtocolConsumer {
        writer: Arc::clone(&writer),
    }));

    // Bound before anything else that could fail late: an endpoint
    // already in use should be a startup error, not a recorder that
    // silently publishes into nothing all day.
    let publisher = match zmq_endpoint {
        Some(endpoint) => {
            let publisher = Arc::new(ZmqPublisher::bind(endpoint)?);
            events.subscribe(Box::new(ZmqEvents::new(Arc::clone(&publisher))));
            Some(publisher)
        }
        None => None,
    };

    let turn = Arc::new(Mutex::new(Turn::default()));

    // Command turns resolve on their own thread: matching is microseconds,
    // but the LLM fallback is a network call, and holding the decode worker
    // for it would stall the next dictation turn behind a command.
    let command_tx = match &commands {
        Some(service) => {
            eprintln!("commands: {}", service.summary());
            let (tx, rx) = std::sync::mpsc::channel::<CommandJob>();
            let service = Arc::clone(service);
            let events = Arc::clone(&events);
            let turn = Arc::clone(&turn);
            let idle = policy.mode.idle_pattern();
            std::thread::Builder::new()
                .name("commands".into())
                .spawn(move || {
                    for job in rx {
                        resolve_command(&service, &events, job);
                        let collecting = turn.lock().unwrap_or_else(|e| e.into_inner()).collecting;
                        if !collecting {
                            events.publish(Event::State {
                                pattern: idle.into(),
                            });
                        }
                    }
                })
                .map_err(|e| format!("could not spawn the command thread: {e}"))?;
            Some(tx)
        }
        None => None,
    };
    let command_word = commands.as_ref().and_then(|s| s.word().map(str::to_string));

    // Built before connecting: an engine that cannot start — a missing
    // model, a URL with no key — should report an error the host can
    // show, not leave Raneen's accept() waiting on a helper that is about
    // to die. Note this reaches the network for a remote engine only when
    // the first segment arrives, so a server that is down does not block
    // startup; it surfaces as a failed turn, which is what the fallback
    // is for.
    let (stt, model_label) = stt::build(
        spec,
        Arc::new(EventSink {
            events: Arc::clone(&events),
            turn: Arc::clone(&turn),
            policy: policy.clone(),
            commands: command_tx,
        }),
    )?;

    let bus = AudioBus::new(crate::bus::audio_bus::DEFAULT_CAPACITY);
    let stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("could not connect to {}: {e}", socket_path.display()))?;

    // The spatial socket, connected now for the same reason the mono one
    // is: a shell that said it would send every channel and then did not
    // listen is a startup error, not a helper that never reports a
    // direction and looks as though nobody spoke.
    let spatial = match spatial {
        Some(input) => {
            let stream = UnixStream::connect(&input.socket).map_err(|e| {
                format!(
                    "could not connect to the spatial socket {}: {e}",
                    input.socket.display()
                )
            })?;
            let bus = AudioBus::new(crate::bus::audio_bus::DEFAULT_CAPACITY);
            // Before ingest, by the rule below.
            let cursor = bus.create_reader();
            Some((input.geometry, stream, bus, cursor))
        }
        None => None,
    };

    let running = Arc::new(AtomicBool::new(true));

    // **Every cursor is created before ingest starts**, and none of them
    // later, because a reader only sees frames written after it exists.
    //
    // This was a latent race for as long as the buses have been here:
    // each consumer created its cursor just before spawning its thread,
    // so anything already on the wire was lost — invisibly, because the
    // audio missed is the audio arriving while the helper is still
    // starting, which in a live session is a quiet room.
    //
    // It stopped being invisible when the wake-word detector arrived.
    // Loading it costs ~150 ms of graph optimisation and buffer priming,
    // and doing that before creating the segment cursor cost the first
    // two frames of every run. A fixture whose speech starts at sample 0
    // then loses the beginning of its first word, which for a wake word
    // is the whole word.
    //
    // Cursors are just a read position, so making them early is free.
    let level_cursor = bus.create_reader();
    let recorder_cursor = bus.create_reader();
    let speaker_cursor = bus.create_reader();
    let mut segment_cursor = bus.create_reader();

    // Socket -> AudioBus. Does nothing else, so a slow consumer can
    // never stall the thread that is draining the kernel buffer.
    {
        let bus = Arc::clone(&bus);
        let running = Arc::clone(&running);
        std::thread::Builder::new()
            .name("audio:ingest".into())
            .spawn(move || ingest(stream, FrameBuffer::default(), bus, running, "audio"))
            .map_err(|e| format!("could not spawn the ingest thread: {e}"))?;
    }

    // Spatial socket -> its own AudioBus -> the direction consumer.
    //
    // **The same AudioBus, not a new type.** A frame is an `Arc<[i16]>` of
    // whatever length, so 80 ms of four interleaved channels is just a
    // longer frame; only the re-blocking needs telling the width. Its own
    // ring means a direction thread that falls behind loses spatial
    // frames and nothing else — the mono path cannot be back-pressured by
    // it (§4.1).
    let ready_spatial = spatial
        .as_ref()
        .map(|(geometry, ..)| crate::protocol::Spatial {
            channels: geometry.channels(),
            geometry: geometry.id.clone(),
        });
    let direction = match spatial {
        Some((geometry, stream, spatial_bus, cursor)) => {
            {
                let spatial_bus = Arc::clone(&spatial_bus);
                let running = Arc::clone(&running);
                let frames = FrameBuffer::interleaved(geometry.channels());
                std::thread::Builder::new()
                    .name("spatial:ingest".into())
                    .spawn(move || ingest(stream, frames, spatial_bus, running, "spatial audio"))
                    .map_err(|e| format!("could not spawn the spatial ingest thread: {e}"))?;
            }
            // Subscribed now, so no wake word is missed; the thread itself
            // starts after `ready` (below), so nothing it says can reach
            // the host before the handshake does.
            let (hotword_tx, hotword_rx) = std::sync::mpsc::channel();
            events.subscribe(Box::new(HotwordListener::new(hotword_tx)));
            let tracker = DirectionTracker::new(
                geometry,
                crate::pipeline::vad::build(policy.detector),
                policy.silence_frames,
            );
            Some((cursor, tracker, hotword_rx))
        }
        None => None,
    };

    // Level metering, on its own cursor. Falling behind here costs a
    // stuttered meter and nothing else.
    {
        let mut cursor = level_cursor;
        let writer = Arc::clone(&writer);
        let running = Arc::clone(&running);
        std::thread::Builder::new()
            .name("audio:levels".into())
            .spawn(move || {
                while running.load(Ordering::Relaxed) {
                    if let Some(frame) = cursor.read(POLL) {
                        let (peak, rms) = audio::levels(&frame);
                        writer.level(peak, &rms);
                    }
                }
            })
            .map_err(|e| format!("could not spawn the level thread: {e}"))?;
    }

    // Always-on recording, on its own cursor. Independent of the
    // segmenter in every way that matters: its own detector, its own
    // pre-roll, no engine. So the hotkey keeps dictating while this runs,
    // and neither can stall the other.
    let recorder = publisher.as_ref().map(|publisher| {
        let mut cursor = recorder_cursor;
        let publisher = Arc::clone(publisher);
        let events = Arc::clone(&events);
        let running = Arc::clone(&running);
        let detector = crate::pipeline::vad::build(policy.detector);
        let silence_frames = policy.silence_frames;
        std::thread::Builder::new()
            .name("audio:recorder".into())
            .spawn(move || {
                recorder::run(
                    &mut cursor,
                    detector,
                    publisher,
                    events,
                    running,
                    silence_frames,
                )
            })
    });
    let recorder = match recorder {
        Some(Ok(handle)) => Some(handle),
        Some(Err(e)) => return Err(format!("could not spawn the recorder thread: {e}")),
        None => None,
    };

    // The format, republished for subscribers that join late.
    //
    // Fast at first, then settling down. PUB/SUB has no replay *and* a
    // subscriber's subscription takes a moment to reach the publisher —
    // ZeroMQ's slow-joiner problem — so anything sent in the first
    // instants after a consumer connects is genuinely lost. A flat 30 s
    // interval means a consumer that starts alongside the core waits half
    // a minute to learn the sample rate, and a consumer that assumes
    // instead of waiting records chipmunks.
    if let Some(publisher) = publisher.as_ref() {
        let publisher = Arc::clone(publisher);
        let running = Arc::clone(&running);
        std::thread::Builder::new()
            .name("zmq:meta".into())
            .spawn(move || {
                let mut published = 0u32;
                while running.load(Ordering::Relaxed) {
                    publisher.meta();
                    published += 1;
                    // 2 s for the first few, then 30 s forever.
                    let interval = if published <= 5 { 10 } else { 150 };
                    for _ in 0..interval {
                        if !running.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            })
            .map_err(|e| format!("could not spawn the meta thread: {e}"))?;
    }

    // Continuous speaker identification, on its own cursor. Like the
    // recorder it is a consumer, not a mode: it never opens a turn, and
    // switching it on changes nothing about dictation except the memory
    // the model occupies.
    //
    // Built before the thread for the same reason the wake word is — a
    // missing model or an unreadable profile store must be a startup
    // error the shell sees, not a thread that dies quietly leaving the
    // helper looking healthy and saying nothing.
    let (speaker_tx, speaker_rx) = std::sync::mpsc::channel();
    let speaker = match policy.speaker_window {
        Some(window) => {
            let identifier = crate::speaker::SpeakerIdentifier::load(
                window,
                policy.speaker_store.as_deref(),
                policy.speaker_threshold,
                policy.speaker_discover,
            )?;
            let mut cursor = speaker_cursor;
            let events = Arc::clone(&events);
            let running = Arc::clone(&running);
            let detector = crate::pipeline::vad::build(policy.detector);
            let silence_frames = policy.silence_frames;
            let interval_frames = policy.speaker_interval_frames;
            let gap_frames = policy.speaker_gap_frames;
            Some(
                std::thread::Builder::new()
                    .name("audio:speaker".into())
                    .spawn(move || {
                        crate::speaker::consumer::run(
                            &mut cursor,
                            detector,
                            identifier,
                            events,
                            running,
                            silence_frames,
                            interval_frames,
                            gap_frames,
                            speaker_rx,
                        )
                    })
                    .map_err(|e| format!("could not spawn the speaker thread: {e}"))?,
            )
        }
        None => {
            // Consume both so they are not silently unused; dropping the
            // receiver also makes any `enroll` command fail loudly rather
            // than vanish into a channel nobody reads.
            drop(speaker_cursor);
            drop(speaker_rx);
            None
        }
    };

    // The wake-word detector is built HERE, not inside the segment
    // thread, so an unreadable model or a mismatched input shape is a
    // startup error the shell sees — the same rule the audio format
    // follows. Loading it in the thread would leave the helper reporting
    // `ready` and then never triggering, which looks like a broken
    // microphone.
    // Loaded whenever a wake word is named, in **every** trigger mode —
    // not only `wakeword`. Detecting and reacting are separate (see the
    // segment loop), so a hotkey app can carry a detector purely to
    // report what it hears.
    let wake_word = if policy.wake_words.is_empty() {
        if policy.mode == TriggerMode::WakeWord {
            return Err("--trigger wakeword needs at least one --wake-word model".into());
        }
        None
    } else {
        let detector = crate::hotword::WakeWord::load(&policy.wake_words)?;
        Some(WakeWordTracker::new(
            detector,
            policy.wake_threshold,
            policy.wake_patience,
            policy.wake_cooldown_frames,
        ))
    };

    // A command word that is not loaded would never fire, and the user
    // would conclude commands are broken rather than misconfigured.
    if let Some(word) = &command_word {
        let loaded = wake_word.as_ref().map(|w| w.names()).unwrap_or_default();
        if !loaded.contains(&word.as_str()) {
            return Err(format!(
                "--command-word {word} is not one of the loaded wake words ({}); add \
                 --wake-word <path to {word}_v0.1.onnx>",
                if loaded.is_empty() {
                    "none".to_string()
                } else {
                    loaded.join(", ")
                }
            ));
        }
    }
    let command_trigger = commands.as_ref().map(|_| CommandTrigger {
        word: command_word.clone(),
    });

    // Segmentation, on its own cursor.
    let segmenter = {
        let turn = Arc::clone(&turn);
        let running = Arc::clone(&running);
        let events = Arc::clone(&events);
        let stt = Arc::clone(&stt);
        let policy = policy.clone();
        std::thread::Builder::new()
            .name("audio:segment".into())
            .spawn(move || {
                segment(
                    &mut segment_cursor,
                    turn,
                    running,
                    events,
                    stt,
                    policy,
                    wake_word,
                    command_trigger,
                )
            })
            .map_err(|e| format!("could not spawn the segment thread: {e}"))?
    };

    writer.ready(stt.name(), &model_label, ready_spatial.as_ref());
    // After `ready`, so the host is listening. A broken commands file is
    // said out loud once; dictation carries on regardless.
    if let Some(error) = commands.as_ref().and_then(|s| s.load_error()) {
        writer.error(&format!("the commands file did not load: {error}"));
    }

    // After `ready`, which is the first line a host may see. Its cursor
    // has existed since before ingest, so starting late loses no audio —
    // the frames wait in the ring.
    let direction = match direction {
        Some((mut cursor, tracker, hotword_rx)) => {
            let events = Arc::clone(&events);
            let running = Arc::clone(&running);
            Some(
                std::thread::Builder::new()
                    .name("spatial:direction".into())
                    .spawn(move || {
                        crate::spatial::consumer::run(
                            &mut cursor,
                            tracker,
                            events,
                            running,
                            hotword_rx,
                        )
                    })
                    .map_err(|e| format!("could not spawn the direction thread: {e}"))?,
            )
        }
        None => None,
    };

    // Commands on the main thread. EOF means Raneen died, and honouring
    // it is the whole reason AD-15 chose a pipe over a socket.
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !handle(
            line,
            &writer,
            &turn,
            &events,
            &speaker_tx,
            commands.as_deref(),
        ) {
            break;
        }
    }

    // Shutdown, in dependency order: stop producing, let the segmenter
    // finish what it holds, drain the engine, then drain consumers.
    //
    // `stt.finish()` sits before `events.shutdown()` on purpose. A decode
    // still in flight has audio the user already spoke; letting it
    // complete into a live bus is the difference between quitting and
    // silently eating the last sentence. Bounded at every step — an
    // unbounded join is exactly the bug that leaves the Python helper
    // orphaned for hours.
    running.store(false, Ordering::Relaxed);
    let _ = segmenter.join();
    if let Some(handle) = speaker {
        // Joined before the engine drains: it owns the profile store and
        // saves on the way out.
        let _ = handle.join();
    }
    if let Some(recorder) = recorder {
        let _ = recorder.join();
    }
    if let Some(direction) = direction {
        // Before the event bus drains, so a settled bearing for speech
        // that was still going on reaches the consumers.
        let _ = direction.join();
    }
    stt.finish();
    events.shutdown();
    writer.bye();
    Ok(())
}

/// Returns false when the command loop should stop.
/// Forward a registry command, or say why it cannot be served.
///
/// The receiver is dropped when identification is off, so a `send` that
/// fails means exactly that — and saying so beats a command that vanishes
/// into a channel nobody reads.
fn send_speaker(
    writer: &EventWriter,
    speakers: &std::sync::mpsc::Sender<crate::speaker::consumer::SpeakerCommand>,
    command: crate::speaker::consumer::SpeakerCommand,
) {
    if speakers.send(command).is_err() {
        writer.error("speaker identification is not enabled (see --speaker-window)");
    }
}

fn handle(
    line: &str,
    writer: &EventWriter,
    turn: &Mutex<Turn>,
    events: &EventBus,
    speakers: &std::sync::mpsc::Sender<crate::speaker::consumer::SpeakerCommand>,
    commands: Option<&CommandService>,
) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        writer.error("malformed JSON");
        return true;
    };
    let Some(cmd) = value.get("cmd").and_then(|c| c.as_str()) else {
        writer.error("expected a JSON object with a 'cmd' field");
        return true;
    };

    match cmd {
        "arm" => set_armed(turn, events, true),
        "disarm" => set_armed(turn, events, false),
        "toggle" => {
            let armed = turn.lock().unwrap_or_else(|e| e.into_inner()).armed;
            set_armed(turn, events, !armed);
        }
        "ping" => {
            let armed = turn.lock().unwrap_or_else(|e| e.into_inner()).armed;
            writer.pong(armed);
        }
        // Naming is the caller's job, not the core's: the core can say
        // "this is the same voice as speaker_0", and only the host knows
        // that is Zeeshan. The first *stateful* command in the protocol.
        "enroll" => {
            let speaker = value.get("speaker").and_then(|v| v.as_str());
            let name = value.get("name").and_then(|v| v.as_str());
            match (speaker, name) {
                (Some(speaker), Some(name)) if !speaker.is_empty() && !name.is_empty() => {
                    send_speaker(
                        writer,
                        speakers,
                        crate::speaker::consumer::SpeakerCommand::Enrol {
                            speaker: speaker.to_string(),
                            name: name.to_string(),
                        },
                    );
                }
                _ => writer.error("enroll wants non-empty 'speaker' and 'name' fields"),
            }
        }
        // The roster, for a host that wants to show it. Answered with a
        // `speakers` event rather than a return value, because every other
        // answer this protocol gives is an event too.
        // Enrolment on purpose: the *next* few seconds of speech become
        // this person. The core does not guess who anybody is any more
        // (see `--speaker-discover`), so this is how anyone gets into the
        // registry at all — and it is the better way regardless, because
        // somebody pressing a button knows who they are where a match
        // score is guessing.
        "learn" => match value.get("name").and_then(|v| v.as_str()) {
            Some(name) => send_speaker(
                writer,
                speakers,
                crate::speaker::consumer::SpeakerCommand::Learn {
                    name: name.to_string(),
                },
            ),
            // An absent name cancels, so a settings sheet that was opened
            // and dismissed does not leave the microphone armed to enrol
            // whoever speaks next.
            None => send_speaker(
                writer,
                speakers,
                crate::speaker::consumer::SpeakerCommand::Learn {
                    name: String::new(),
                },
            ),
        },
        "speakers" => send_speaker(
            writer,
            speakers,
            crate::speaker::consumer::SpeakerCommand::List,
        ),
        "forget" => match value.get("speaker").and_then(|v| v.as_str()) {
            Some(speaker) if !speaker.is_empty() => send_speaker(
                writer,
                speakers,
                crate::speaker::consumer::SpeakerCommand::Forget {
                    speaker: speaker.to_string(),
                },
            ),
            _ => writer.error("forget wants a non-empty 'speaker' field"),
        },
        // --- commands (AD-26) ---
        //
        // `try` opens one command turn now, with no wake word: the Try
        // screen's "say it and see what it matches". Its result carries
        // `trial: true`, which a host must never act on.
        "try" | "commands" | "teach" | "unlearn" if commands.is_none() => {
            writer.error("commands are not enabled (see --commands)");
        }
        "try" => {
            turn.lock().unwrap_or_else(|e| e.into_inner()).try_pending = true;
        }
        "commands" => {
            if let Some(service) = commands {
                writer.commands(service.listing());
            }
        }
        // "That sentence means this command": the shape is learned, so the
        // next time it — or any sentence of the same shape — matches.
        "teach" => {
            let command = value.get("command").and_then(|v| v.as_str());
            let text = value.get("text").and_then(|v| v.as_str());
            match (commands, command, text) {
                (Some(service), Some(command), Some(text)) => match service.teach(command, text) {
                    Ok(_) => writer.commands(service.listing()),
                    Err(e) => writer.error(&format!("teach: {e}")),
                },
                _ => writer.error("teach wants 'command' and 'text' fields"),
            }
        }
        "unlearn" => {
            let command = value.get("command").and_then(|v| v.as_str());
            let phrase = value.get("phrase").and_then(|v| v.as_str());
            match (commands, command, phrase) {
                (Some(service), Some(command), Some(phrase)) => {
                    match service.unlearn(command, phrase) {
                        Ok(()) => writer.commands(service.listing()),
                        Err(e) => writer.error(&format!("unlearn: {e}")),
                    }
                }
                _ => writer.error("unlearn wants 'command' and 'phrase' fields"),
            }
        }
        "quit" => return false,
        other => {
            // Answered rather than ignored, so a host built against a
            // newer protocol finds out. Same rule as sidecar.py.
            writer.error(&format!("unknown command: {other}"));
        }
    }
    true
}

/// Flip the turn, and publish only the states this layer actually owns.
///
/// `armed` is published here because it must be immediate — it is the
/// user's confirmation that the key landed. The closing pair, `think`
/// then `disarmed`, belongs to the segmenter and the sink: only they know
/// when the audio has been decoded, and publishing `disarmed` here would
/// put it *before* `think` on the wire and flash the indicator backwards.
fn set_armed(turn: &Mutex<Turn>, events: &EventBus, armed: bool) {
    let nobody_is_collecting = {
        let mut state = turn.lock().unwrap_or_else(|e| e.into_inner());
        if state.armed == armed {
            return;
        }
        state.armed = armed;
        state.generation += 1;
        !armed && !state.collecting
    };

    if armed {
        events.publish(Event::Triggered {
            source: "hotkey".into(),
            frame: None,
        });
    }
    events.publish(Event::VoiceActivity {
        started: armed,
        source: "hotkey".into(),
        duration: 0.0,
    });

    if armed {
        events.publish(Event::State {
            pattern: "armed".into(),
        });
    } else if nobody_is_collecting {
        // Disarmed before the segmenter ever opened the segment. There
        // is no audio and nothing will be transcribed, so close the
        // indicator here or it stays lit.
        events.publish(Event::State {
            pattern: "disarmed".into(),
        });
    }
}

/// One command turn's transcript → `command` or `command_unmatched`.
fn resolve_command(service: &CommandService, events: &EventBus, job: CommandJob) {
    match service.resolve(&job.text) {
        Outcome::Matched(m) => {
            eprintln!(
                "command: {} {} ({}, {:?})",
                m.command,
                m.slots_json(),
                m.via.as_str(),
                job.text
            );
            events.publish(Event::Command {
                name: m.command.clone(),
                slots: m.slots_json(),
                text: job.text,
                via: m.via.as_str(),
                shape: m.shape,
                trial: job.trial,
            });
        }
        Outcome::Unmatched { shape, reason } => {
            eprintln!("command: none for {:?} — {}", job.text, reason.describe());
            events.publish(Event::CommandUnmatched {
                text: job.text,
                reason: reason.code(),
                detail: reason.describe(),
                shape,
                trial: job.trial,
            });
        }
    }
}

/// What the segmenter needs to open command turns.
struct CommandTrigger {
    /// The wake word that opens one; `None` leaves only `try`.
    word: Option<String>,
}

/// The segmenter's view of an open command turn.
#[derive(Default)]
struct CommandTurn {
    trial: bool,
    frames: usize,
    speech: usize,
    quiet: usize,
}

/// Drain a socket into a bus. Deliberately the only thing it does.
fn ingest(
    mut stream: UnixStream,
    mut frames: FrameBuffer,
    bus: Arc<AudioBus>,
    running: Arc<AtomicBool>,
    what: &str,
) {
    let mut chunk = vec![0u8; audio::CHUNK_BYTES * 4];

    while running.load(Ordering::Relaxed) {
        let read = match stream.read(&mut chunk) {
            Ok(0) => break, // the host closed the socket
            Ok(n) => n,
            Err(e) => {
                eprintln!("{what} socket read failed: {e}");
                break;
            }
        };
        for frame in frames.push(&chunk[..read]) {
            bus.publish(Frame::from(frame.into_boxed_slice()));
        }
    }
    eprintln!("{what} stream ended");
}

/// Decide when turns open and close, and feed the engine.
///
/// Reads from its own cursor, so it competes with nobody. Holds only the
/// pre-roll window — the turn's audio belongs to the engine the moment
/// the turn opens.
#[allow(clippy::too_many_arguments)]
fn segment(
    cursor: &mut AudioBusReader,
    turn: Arc<Mutex<Turn>>,
    running: Arc<AtomicBool>,
    events: Arc<EventBus>,
    stt: Arc<dyn Stt>,
    policy: Policy,
    mut wake_word: Option<WakeWordTracker>,
    commands: Option<CommandTrigger>,
) {
    let detector = crate::pipeline::vad::build(policy.detector);
    let mut tracker = VoiceActivityTracker::new(detector, policy.silence_frames);
    eprintln!(
        "vad: {} / trigger: {:?} / stt: {}{}",
        tracker.detector_name(),
        policy.mode,
        stt.name(),
        match &wake_word {
            Some(w) => format!(" / wake words: {}", w.names().join(", ")),
            None => String::new(),
        }
    );
    let pre_roll_samples = policy.pre_roll_frames * audio::CHUNK_SAMPLES;
    let max_samples = (policy.max_seconds * audio::SAMPLE_RATE as f32) as usize;

    // The rolling window of the recent past, kept only while idle. When a
    // turn opens it is handed to the engine as pre-roll and cleared —
    // from then on frames go straight through, and this segmenter never
    // holds the turn's audio at all.
    //
    // There is no cursor rewind here: in `vad` mode the segmenter must
    // read every frame to run the detector, so it can never be parked far
    // enough behind for a rewind to mean anything.
    let mut pre_roll: Vec<i16> = Vec::new();
    let mut collecting = false;
    let mut collected = 0usize;
    let mut generation = 0u64;
    // Set while the open turn is a command turn (AD-26).
    let mut command_turn: Option<CommandTurn> = None;

    while running.load(Ordering::Relaxed) {
        // A timeout is not a reason to skip the turn logic.
        //
        // Closing used to live behind `let Some(frame) = ... else
        // { continue }`, which meant a `disarm` arriving after the audio
        // stopped was never acted on: no frame, no evaluation, turn open
        // forever. A live microphone hides it, because frames keep
        // coming — so it would have surfaced as a hang only when the
        // stream stalled, which is the worst time to discover it.
        let frame = cursor.read(POLL);

        // The detector runs on every frame regardless of mode. AD-12:
        // the VAD keeps publishing either way, because the indicator
        // still wants to know when you are speaking; the mode only
        // decides whose stop is allowed to close a segment.
        let transition = frame.as_ref().and_then(|f| tracker.process(f));
        if let Some(edge) = transition {
            events.publish(Event::VoiceActivity {
                started: matches!(edge, Transition::Started),
                source: "vad".into(),
                duration: match edge {
                    Transition::Started => 0.0,
                    Transition::Stopped { frames } => {
                        frames as f32 * audio::CHUNK_SAMPLES as f32 / audio::SAMPLE_RATE as f32
                    }
                },
            });
        }

        let (armed, current_generation) = {
            let state = turn.lock().unwrap_or_else(|e| e.into_inner());
            (state.armed, state.generation)
        };

        // --- the wake word: reported in every mode, obeyed in one ---
        //
        // **Detecting a wake word and acting on one are different
        // things**, and separating them is what lets the macOS app carry
        // a detector without changing what the app does. The hotkey stays
        // the only thing that opens a turn; the detection still reaches
        // every consumer on the ZeroMQ bus as `hotword_detected`.
        //
        // This is the recorder's lesson applied again (AD-19): a wake
        // word is a *consumer* of audio that happens to publish, and only
        // `TriggerMode::WakeWord` promotes it to a boundary owner.
        //
        // Scored on every frame, including while a turn is open: the
        // detector is stateful over ~1.3 s, so skipping frames while
        // collecting would leave a hole in its context and a useless
        // score on the next utterance.
        let wake_fired: Option<String> = match (&mut wake_word, &frame) {
            (Some(tracker), Some(frame)) => match tracker.push(frame) {
                Ok(fired) => fired,
                Err(error) => {
                    // Report, do not abandon the turn loop: a failing
                    // detector must not also stop dictation from closing
                    // a segment already in flight.
                    eprintln!("wake word: {error}");
                    None
                }
            },
            _ => None,
        };
        if let Some(name) = &wake_fired {
            // Published whether or not it opens anything. `source` is the
            // word's own name (AD-7), so a consumer can tell `alexa` from
            // `hey_jarvis` from the hotkey.
            events.publish(Event::Triggered {
                source: name.clone(),
                // The frame just scored: the cursor has moved past it.
                frame: Some(cursor.position().saturating_sub(1)),
            });
        }

        // --- should a turn open, and who opened it? ---
        //
        // The source travels with the decision rather than being derived
        // from the mode afterwards, because with several wake words
        // loaded the mode no longer determines the name — `alexa` and
        // `hey_jarvis` are the same mode and different sources (AD-7).
        let open_source: Option<String> = match policy.mode {
            TriggerMode::Hold => armed.then(|| "hotkey".to_string()),
            TriggerMode::Vad => {
                matches!(transition, Some(Transition::Started)).then(|| "vad".to_string())
            }
            // `Vad` behind a gate. The gate is checked at the edge, not
            // continuously, so enabling mid-sentence does not capture
            // half of it.
            TriggerMode::Toggle => (armed && matches!(transition, Some(Transition::Started)))
                .then(|| "vad".to_string()),
            TriggerMode::WakeWord => wake_fired.clone(),
        };

        // --- a command turn: the command word, or the host's `try` ---
        //
        // Checked before the dictation trigger so the command word wins
        // when it is also a `--trigger wakeword` word: one word, one turn.
        //
        // Under `hold`, a held key is someone dictating on purpose, so the
        // command word does not interrupt it. Where the VAD owns the
        // boundary, the wake word's own speech has already opened a
        // dictation turn by the time it is recognised; that turn holds
        // nothing but the wake word, so it is dropped and the command turn
        // takes over.
        let command_open: Option<bool> = match &commands {
            Some(trigger) if command_turn.is_none() => {
                let word_fired = trigger.word.is_some() && wake_fired == trigger.word;
                if word_fired && (!collecting || policy.mode.vad_owns_boundaries()) {
                    Some(false)
                } else if !collecting {
                    let mut state = turn.lock().unwrap_or_else(|e| e.into_inner());
                    std::mem::take(&mut state.try_pending).then_some(true)
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some(trial) = command_open {
            if collecting {
                stt.cancel();
            }
            let id = {
                let mut state = turn.lock().unwrap_or_else(|e| e.into_inner());
                state.generation += 1;
                state.command = Some((state.generation, trial));
                state.collecting = true;
                state.generation
            };
            generation = id;
            collecting = true;
            command_turn = Some(CommandTurn {
                trial,
                ..CommandTurn::default()
            });
            stt.begin_turn(generation);
            collected = pre_roll.len();
            if !pre_roll.is_empty() {
                stt.push(&pre_roll);
                pre_roll.clear();
            }
            // Under every trigger, `hold` included: the host has to show
            // that it is listening for a command.
            events.publish(Event::State {
                pattern: "listen".into(),
            });
        } else if open_source.is_some() && !collecting {
            collecting = true;
            generation = current_generation;
            turn.lock().unwrap_or_else(|e| e.into_inner()).collecting = true;

            stt.begin_turn(generation);
            // The pre-roll is the turn's first audio. A key press is an
            // exact instant and needs little; the VAD only reports
            // "started" after its threshold, so without this the
            // recording begins ~240 ms into the first word.
            collected = pre_roll.len();
            if !pre_roll.is_empty() {
                stt.push(&pre_roll);
                pre_roll.clear();
            }

            // In wake-word mode the detection was already published
            // above, on the frame it fired. Publishing again here would
            // put two `hotword_detected` events on the wire for one
            // spoken word — which is exactly what the cooldown exists to
            // prevent, so it would read as the cooldown being broken.
            if policy.mode != TriggerMode::WakeWord {
                events.publish(Event::Triggered {
                    source: open_source.clone().unwrap_or_else(|| "vad".into()),
                    frame: None,
                });
            }
            if policy.mode != TriggerMode::Hold {
                events.publish(Event::State {
                    pattern: "listen".into(),
                });
            }
        }

        if let Some(frame) = &frame {
            if collecting {
                stt.push(frame);
                collected += frame.len();
            } else {
                pre_roll.extend_from_slice(frame);
            }
        }

        if !collecting {
            // Idle: keep only enough history to serve as pre-roll.
            if pre_roll.len() > pre_roll_samples {
                pre_roll.drain(..pre_roll.len() - pre_roll_samples);
            }
            continue;
        }

        // --- should a command turn close? ---
        if let Some(command) = command_turn.as_mut() {
            if frame.is_some() {
                command.frames += 1;
                let speaking = tracker.is_active() && tracker.silence_run() == 0;
                if speaking && command.frames > COMMAND_GRACE_FRAMES {
                    command.speech += 1;
                    command.quiet = 0;
                } else if !speaking && command.speech >= COMMAND_SPEECH_FRAMES {
                    command.quiet += 1;
                }
            }
            let started = command.speech >= COMMAND_SPEECH_FRAMES;
            let finished = started && command.quiet >= COMMAND_SILENCE_FRAMES;
            let too_long = command.frames >= COMMAND_MAX_FRAMES;
            let nobody_spoke = !started && command.frames >= COMMAND_WAIT_FRAMES;
            if !(finished || too_long || nobody_spoke) {
                continue;
            }
            let trial = command.trial;
            command_turn = None;
            collecting = false;
            turn.lock().unwrap_or_else(|e| e.into_inner()).collecting = false;
            if nobody_spoke {
                // Nothing to transcribe. Said, so the Try screen can say
                // "I heard nothing" and the indicator closes.
                stt.cancel();
                events.publish(Event::CommandUnmatched {
                    text: String::new(),
                    reason: "no_speech",
                    detail: "nothing was said after the command word".into(),
                    shape: String::new(),
                    trial,
                });
                events.publish(Event::State {
                    pattern: policy.mode.idle_pattern().into(),
                });
            } else {
                events.publish(Event::State {
                    pattern: "think".into(),
                });
                stt.end_turn();
            }
            continue;
        }

        // --- should the turn close? ---
        let vad_stopped = policy.mode.vad_owns_boundaries()
            && matches!(transition, Some(Transition::Stopped { .. }));
        let host_stopped = policy.mode == TriggerMode::Hold && !armed;
        // AD-11: a forced cut transcribes. Returning without decoding is
        // what silently ate 30 s of speech before it was made a policy.
        let too_long = collected >= max_samples;

        if !(vad_stopped || host_stopped || too_long) {
            continue;
        }

        let rolling_on = too_long && !vad_stopped && !host_stopped && policy.continuous;
        if !rolling_on {
            collecting = false;
            turn.lock().unwrap_or_else(|e| e.into_inner()).collecting = false;
            if policy.mode == TriggerMode::Hold {
                // The key closed the turn, so the tracker must not then
                // report a stop of its own into the next one.
                tracker.reset();
            }
        } else {
            eprintln!(
                "segment hit {:.0}s — transcribing and rolling into the next",
                policy.max_seconds
            );
        }

        events.publish(Event::State {
            pattern: "think".into(),
        });
        stt.end_turn();

        if rolling_on {
            // The continuation carries the same generation: it is the
            // same turn, so a result from either half is equally current.
            // `collecting` stays true, which is what tells the sink not
            // to return the indicator to idle — the user never stopped.
            stt.begin_turn(generation);
            collected = 0;
        }
    }

    // The stream ended or the host quit with a turn still open. Cancel
    // rather than transcribe: `finish` is about to drain work the user
    // asked for, and half an utterance nobody closed is not that.
    if collecting {
        stt.cancel();
    }
}
