# Direction of Arrival — Design Spec

**Status:** steps 0 (measure the hardware), 1 (protocol + fixtures +
harness), 2 (core DSP), 3 (core wiring) and 4 (Pi shell, live on pi-bot)
done 2026-11-28 — results in §8.1–§8.4. Step 5 (LED ring points at the
speaker, `zmq_leds.py`) done 2026-11-29, after the tap test corrected the
channel order (§8.1); confirmed live. Step 6 not started. The wire
contract now lives in `protocol/README.md`; where the two differ, that wins.
**Created:** 2026-11-28
**Target:** Rust core (`crates/raneen-core`), Pi shell (`packages/voice-assistant`)
**Audience:** whoever implements it, with no prior context

---

## 1. What we want

When someone speaks, the core should say **where they are**: an azimuth in
degrees, on the wire, for any consumer.

- The LED ring lights the LED that faces the speaker on a wake word.
- The robot turns towards whoever said "alexa".
- Later: delay-and-sum beamforming towards that direction, for a cleaner
  signal into STT in a noisy room.

It is a capability **only some hardware has**. The ReSpeaker 4-Mic HAT has a
square array; a MacBook has one usable mic; a USB headset has one. So it must
be **additive and optional**, exactly like `speaker_identified` and `partial`:
a shell without an array changes nothing and a consumer that ignores the new
event behaves exactly as before.

## 2. The decision in one paragraph

**The shell captures every channel and declares the array's geometry as data;
the core computes the direction; consumers react to a new `direction` event.**
The mono audio socket is left byte-identical. Multichannel audio arrives on a
**second, optional socket**, and a new core consumer — its own cursor, its own
thread, like the recorder and the speaker identifier — turns it into events.

```
            ┌──────────────── SHELL (Pi: voice-assistant) ────────────────┐
 ReSpeaker  │ arecord -c 4 ─┬─ channel 0 ──────────▶ audio.sock  (mono)    │  unchanged
 4-mic HAT ─┤               └─ all 4 interleaved ──▶ spatial.sock (4 ch)   │  NEW, optional
            │ mic-arrays/respeaker-4mic.json ──▶ --mic-geometry            │  NEW, data
            └──────────────────────────────────────────────────────────────┘
                                   │
            ┌──────────────── CORE (raneen-core) ─────────────────────────┐
            │ AudioBus   (mono)  ─▶ segmenter / recorder / speaker  (as is)│
            │ SpatialBus (N ch)  ─▶ DirectionConsumer ─┐              NEW  │
            │ EventBus ◀── hotword_detected ───────────┤                   │
            │          ──▶ direction {azimuth, confidence, trigger, …} NEW │
            └────────────────────────────── │ ───────────────────────────┘
                                            ▼ ZMQ `event`, stdout
                         LED ring (points)   robot (turns)   anything else
```

## 3. Why the boundary is here (and not elsewhere)

### 3.1 Why not "the shell computes direction"

It is tempting: the shell owns the hardware, the geometry is a hardware fact,
and AD-16 says platform-specific signal work belongs to the platform. But
AD-16's argument for putting *resampling* in the shell was that **the OS
already ships a better resampler than we would write** (`AVAudioConverter`,
PortAudio). There is no OS library for GCC-PHAT. Putting it in the shell means
writing correctness-critical DSP **once per shell** — Python on the Pi, Swift
if a Mac ever has an array — which is the duplication AD-16 was avoiding.

It also puts the computation on the wrong side of the timing. Direction is
only meaningful *during speech*, and the most useful moment is *the wake
word*. Both are core facts: the VAD and the hotword detector live there, and so
does event fan-out (EventBus → ZMQ). A shell computing direction would have to
read core events back off stdout to know when to look, then push its answer
back in through the command channel to get it published. That is a round trip
through two processes to annotate an event the core already has.

### 3.2 Why not "the core takes N channels on the existing socket"

That breaks the contract for every existing shell and forces the core to
downmix — a format conversion, which AD-16 assigns to the shell. Averaging four
unaligned mics is also not neutral: the inter-mic delays that make direction
possible comb-filter the mono mix. The mono stream stays the shell's job
(channel 0, or later a beamformed mix); the spatial stream is an **additional
raw observation**, not a replacement.

### 3.3 Why not "a ZMQ consumer computes direction"

The network `audio` topic is mono and speech-gated, by design (it is what the
recorder archives). Publishing four raw channels to every subscriber would
quadruple bandwidth for one consumer, and the robot's other programs would each
need DSP to use it. Direction is a fact about the sound, so it belongs in the
layer that turns sound into facts.

### 3.4 Where the geometry lives: the shell, as data

Mic positions are a property of the board **and how it is mounted** — on the
robot the HAT might be rotated 90°. The core must not hardcode any board (AD-5:
the core does not know the config format; AD-11: policy is caller-supplied). So
the shell passes a small JSON file; the core only does geometry math on it.

## 4. Wire changes (protocol/README.md)

All additive. An old shell, old consumer, or the Python core sees no change.

### 4.1 Spatial socket — shell → core

```
raneen-core serve … --audio-socket /run/raneen/audio.sock \
                    --spatial-socket /run/raneen/spatial.sock \
                    --mic-geometry /path/respeaker-4mic.json
```

- PCM16, **same sample rate as the mono stream**, `channels` interleaved
  (from the geometry file). Same 80 ms re-blocking in the core as the mono
  stream (AD-16: re-blocking is core bookkeeping).
- **Sample-aligned with the mono socket**: the shell writes both from the same
  capture buffer, so frame *n* on one is frame *n* on the other. The core
  pairs them by frame count, never by arrival time.
- Optional. Absent → no `SpatialBus`, no `DirectionConsumer`, no events.
- Never back-pressures the mono path: if the spatial reader falls behind, its
  ring drops frames for that consumer only (the AudioBus "slow consumer"
  rule).
- `ready` gains `spatial: {channels, sample_rate, geometry}` when enabled, so a host can
  tell from the handshake whether direction is coming.

### 4.2 Geometry file

```json
{
  "id": "respeaker-4mic",
  "mics": [[-0.02874, 0.02874], [0.02874, 0.02874], [0.02874, -0.02874], [-0.02874, -0.02874]],
  "forward_deg": 0,
  "speed_of_sound": 343.0,
  "notes": "…"
}
```

- `mics`: metres, x/y in the board's plane, **in channel order**. Planar
  array, so **azimuth only** — no elevation.
- **Frame:** +x points at LED 0, +y at LED 3, so azimuth increases with LED
  index and LED *k* is at *k*·30°. That is the frame `LedPattern.wakeup`
  already uses, so the ring needs no offset.
- `forward_deg`: rotation of the board relative to "forward" on whatever it
  is mounted on, so azimuth 0 means *the robot's front*, not *LED 0*.
- `notes`: free text; the core ignores unknown keys.
- Measured values, not placeholders: see §8.1. The file is
  `packages/voice-assistant/config/mic-arrays/respeaker-4mic.json`.

### 4.3 `direction` event — core → everyone (stdout and ZMQ `event`)

| Field | Meaning |
| --- | --- |
| `azimuth` | degrees in [0, 360), in the geometry file's frame (from +x towards +y) less `forward_deg` |
| `confidence` | 0–1, GCC-PHAT peak sharpness; consumers should ignore < ~0.3 |
| `trigger` | `"hotword"` (computed over the wake word) \| `"voice"` (running, while someone speaks) |
| `settled` | `true` on the last estimate for a stretch of speech, as in `speaker_identified` |
| `started_at`, `ended_at` | the audio window the estimate covers, in seconds of audio since ingest began — the clock `speaker_identified` uses |

**A separate event, not a field on `hotword_detected`.** The hotword fires
on the segmenter thread; computing direction there would put DSP on the hot
path, and holding the event until direction is ready would delay every
consumer of the wake word. So `hotword_detected` is published as today and a
`direction` with `trigger: "hotword"` follows within a few ms. (The LED
consumer already reads a `direction` field on `hotword_detected`; it will be
changed to listen for this event instead.)

## 5. Core layout (`crates/raneen-core/src/`)

| File | What it holds |
| --- | --- |
| `spatial/mod.rs` | module docs: the decision above, in short |
| `spatial/geometry.rs` | parse the JSON; mic pairs; max lag per pair at this sample rate |
| `spatial/gcc_phat.rs` | cross-power spectrum, PHAT weighting, interpolated peak → TDOA. Pure functions, `realfft` (already a dependency via `kaldi-native-fbank`) |
| `spatial/doa.rs` | TDOAs from all pairs → azimuth + confidence (least squares over pair directions) |
| `spatial/consumer.rs` | `DirectionConsumer`: own `SpatialBus` cursor, own VAD gate, publishes `trigger: "voice"` every ~0.5 s of speech; subscribes to the EventBus for `hotword_detected` and computes over the last ~1 s for `trigger: "hotword"` |
| `bus/audio_bus.rs` | **unchanged** — decided: a second `AudioBus` instance carries the spatial frames, since a frame is an `Arc<[i16]>` of any length. Only `audio::FrameBuffer` learned a width (`interleaved(n)`) |
| `serve.rs` | ingest thread for the spatial socket; start the consumer when the flag is set |
| `main.rs` | `--spatial-socket`, `--mic-geometry` (and `RANEEN_*` equivalents) |
| `broadcast/publisher.rs` | map the new event onto the wire |

**Resolution note.** At 16 kHz, 8 cm across the array is only ~3.8 samples
of delay, so integer-lag GCC-PHAT gives coarse angles. Interpolate the
cross-correlation (zero-pad the IFFT, ×48 at 16 kHz) for sub-sample delays.
**Measured: that is enough** — the same takes decimated from 48 kHz to 16 kHz
give the same azimuth to within 0.6° (§8.1). The spatial stream runs at
16 kHz, like the mono one.

**Band-limit the PHAT weighting to ~300–3500 Hz.** The AC108 has strong
electrical noise (tones near 8.6 kHz and 18.9 kHz, 93 % of the idle noise
power above 4 kHz, coherent across channels). Whitened, those bins vote for
zero lag and drag every estimate to 0 — the first analysis pass did exactly
that. Zeroing the cross-spectrum outside the speech band fixes it.

**Cost.** Two diagonal pairs, a 1024-point FFT per pair every 0.5 s of speech:
well under 1 ms on a Pi 4. It runs only while the VAD says someone is talking.

## 6. Pi shell (`packages/voice-assistant`)

ROADMAP step 12 says the Pi's shell should stop running its own pipeline and
feed the core. This is the first piece of that.

| File | What it holds |
| --- | --- |
| `src/voice_assistant/adapters/core_feeder.py` | capture N channels (`arecord -c 4`), listen on both sockets, write channel 0 to the mono socket and all channels to the spatial one, in lockstep. Stdlib only (`array` slicing), so it runs on the system Python like the LED service |
| `config/mic-arrays/respeaker-4mic.json` | the geometry, measured in §8 step 0 |
| `systemd/raneen-core.service` + launcher | replaces today's `bin/mic-capture` + `socat` on pi-bot |

The macOS app and `voice-desktop` change nothing.

## 7. Consumers

- **LED ring** (`consumers/led/zmq_leds.py`): on `direction` with
  `trigger: "hotword"` and enough confidence, `wakeup(azimuth + led_offset)`.
  The LED ring's own rotation relative to the mics is the consumer's
  setting, not the core's.
- **Robot** (future, its own repo): turn towards `trigger: "hotword"`; track
  `trigger: "voice"` while the person keeps talking.
- **Python core / voice-desktop**: no direction. Declared optional in the
  protocol; conformance skips it when `ready.spatial` is absent.

## 8. Build order

0. **Measure the hardware** (no code yet). Stop `raneen-core` briefly; record
   4 channels from `hw:seeed4micvoicec` at 16 kHz; confirm all 4 carry
   independent signal; clap at mic 0, 1, 2, 3 in turn to get the **channel
   order** and the **LED-to-mic offset**. Write `respeaker-4mic.json`.
1. **Protocol + fixture.** Spec the socket and event in `protocol/README.md`.
   Add `tools/make-direction-fixture.py`: take `wake-word.wav`, synthesise
   4 channels with exact delays for known angles (0°, 90°, 225°…). Extend
   `conform.py` to assert azimuth within ±15° when `ready.spatial` is present.
2. **Core DSP, unit-tested.** `geometry`, `gcc_phat`, `doa` against
   synthetic delays — no sockets, no hardware.
3. **Core wiring.** Spatial ingest, bus, consumer, flags, publisher. Pass
   the fixture through `conform.py`.
4. **Pi shell.** `core_feeder.py`; switch pi-bot's service to it.
5. **LED consumer** listens for `direction`.
6. **Measure on hardware.** Speak from 8 marked positions around the Pi;
   record error per position. That number decides whether 16 kHz is enough.

Steps 1–3 need nothing but this laptop. Step 0 and 6 need someone in the room.

### 8.1 Step 0 results (pi-bot, 2026-11-28)

Recorded with `tools/mic-array-clap-test.py` (4 ch, S32_LE, 48 kHz from
`hw:seeed4micvoicec`), analysed with `tools/analyze-clap-test.py`. Data:
`~/clap-test-20261128-1150` on the laptop.

- **All four channels are independent mics**, sample-aligned (pairwise delays
  close: τ01 + τ12 = τ02 within 2–4 µs).
- **Geometry:** a square, 81.3 mm diagonal (57.5 mm side). Fitting that shape
  to the measured delays leaves 0.4 µs rms — the published size is right.
- **Channel order** (azimuth in the LED frame, §4.2) — **corrected
  2026-11-29** by `tools/mic-tap-test.py`: tap next to one mic hole at a time,
  the loudest channel is that mic (18–22 dB above the rest on three mics,
  5 dB on the fourth), and the user reads off the nearest LED. No acoustics
  involved, so walls cannot fool it:

  | ALSA ch | angle | sits between LEDs |
  | --- | --- | --- |
  | 0 | 225° | 7 and 8 (the user's "mic 1") |
  | 1 | 315° | 10 and 11 |
  | 2 | 45° | 1 and 2 |
  | 3 | 135° | 4 and 5 |

  The 2026-11-28 fit from speech picked this layout's **mirror image**
  (ch0 135°, ch1 45°, ch2 315°, ch3 225°): of the 8 square layouts the
  delays fit equally well, the speech takes (near a wall) favoured the wrong
  one. Live, it put a user sitting between ch2 and ch3 at ~270–285° instead
  of ~90°. `direction-90.wav` / `direction-225.wav` were regenerated on the
  corrected geometry.
- **Accuracy, speech from ~1 m:** LED 3 → 88.5° (expect 90), LED 6 → 200°
  (180), LED 9 → 247.5° (270); ±2–4° frame to frame. The ~20° misses on 6
  and 9 are about how precisely someone stands "in the direction of an LED";
  step 6 with marked positions will tell. The fit also puts the mouth ~25–28°
  above the board, which is what standing 1 m from a desk looks like.
- **16 kHz is enough** — same azimuth as 48 kHz within 0.6°.
- **Claps are unusable** at ~10 cm: they saturate all four channels for
  ~50 ms. Speech at 1 m peaks around −4 dBFS. If the robot needs to hear
  loud nearby sounds, lower the AC108 capture gain.
- Take `speech_led00` and claps 0–2 have no signal (missed cues), so a
  0°/30°/60° check is still owed — step 6 covers it.
- **LED index runs clockwise** seen from above (tap test, 2026-11-29).

### 8.2 Step 2 results — `crates/raneen-core/src/spatial/`

`geometry.rs`, `gcc_phat.rs`, `doa.rs` as in §5, plus an offline
`raneen-core direction --mic-geometry FILE take.wav …` that runs the same
code over recordings (for step 6) and prints an estimate per 0.5 s window.

Choices made while implementing, beyond §5:

- **Cross-spectra are summed over the window, then PHAT-weighted** —
  loud frames outvote quiet ones. 1024-sample Hann frames, hop 512.
- **The correlation is evaluated directly at candidate delays** (±max lag
  plus one sample, 1/16-sample grid, parabolic refinement), not by a
  zero-padded IFFT.
- **Least squares over all six pairs**, weighted by coherence², for the
  slowness vector; its length gives elevation and the plausibility check.
- **Confidence = mean pair coherence × consistency (residual) ×
  plausibility (`|v|·c` in 0.3–1.15).** The last factor is what stops
  identical channels — perfectly coherent at zero lag — from reading as
  certain.

Measured with the Rust code on the pi-bot takes (decimated to 16 kHz):

| take | whole-take azimuth | confidence | speech windows |
| --- | --- | --- | --- |
| LED 3 | 89.6° | 0.67 | 85–97°, conf 0.49–0.73 |
| LED 6 | 199.9° | 0.85 | 199.7–200.3°, conf 0.79–0.86 |
| LED 9 | 247.1° | 0.89 | 245.5–248.9°, conf 0.84–0.87 |

Fixtures: 90.0° and 225.0°, confidence 1.00. Synthetic sweep: every 15°
at 0°, 25° and 50° elevation within 1°.

**Seen, not yet acted on:** after the speech in the LED 6 and LED 9 takes,
some quiet windows still score 0.4–0.6 at a steady bearing (~250°, ~155°)
with elevation ~0 — consistent with a real noise source on the desk, such
as a laptop fan. That is a true fact about the room, and the consumer
only estimates while the VAD says someone is talking (§5), so it does not
reach the wire. If it ever does, the fix is in the gate, not the DSP.

### 8.3 Step 3 results — the running core

`spatial/consumer.rs` (`DirectionTracker`, `HotwordListener`, the thread),
wired in `serve.rs`; `--spatial-socket` / `--mic-geometry` (and
`RANEEN_SPATIAL_SOCKET` / `RANEEN_MIC_GEOMETRY`) in `main.rs`, both or
neither; `ready.spatial`; `direction` on stdout and ZMQ.

Choices made while implementing, beyond §5:

- **The spatial stream reuses `AudioBus`** — a second instance, its own
  ring (§5 table). The consumer's VAD runs on **channel 0**, which is the
  mono stream, so there is no frame-by-frame pairing of two buses.
- **`voice`**: frames the VAD called speech (not merely an open utterance)
  accumulate; every 6 of them (0.48 s) give a running bearing, and the
  stop gives a `settled` one **over the whole stretch**.
- **`hotword`**: on a `hotword_detected` whose source is a word (not
  `hotkey`/`vad`), the 13 frames (1.04 s) **ending at the frame the word
  fired on**, speech or not — the VAD needs 3 frames to open, half a short
  wake word. The core's `Triggered` event carries that frame index (not on
  the wire); the consumer keeps 4 s of history and waits ≤ 0.5 s if it has
  not reached the frame yet. *First version measured "the last second" at
  the moment the event arrived instead — wrong whenever the direction
  thread ran ahead of the slower wake-word detector, which step 4's
  feeder-plus-core run showed (47.9° at confidence 0, over silence).*
- Bearings of any confidence are published; the threshold is the
  consumer's. Wire values are rounded to 0.1° and 0.01.

Measured with the release build under `conform.py`, stand-in STT:

| case | result |
| --- | --- |
| `--trigger wakeword`, fixture at 90° | `hotword` 90.0°, conf 1.00, plus 5 `voice` at 90.0° — PASS |
| `--trigger wakeword`, fixture at 225° | `hotword` 225.0°, conf 1.00, plus 5 `voice` at 225.0° — PASS |
| `--trigger vad`, fixture at 225° | 5 `voice` at 225.0° (last `settled`) — PASS |
| no spatial flags | events identical to before, no `spatial` in `ready` — PASS |
| `--expect-azimuth 270` against the 90° fixture | FAIL, 180° off — the harness bites |
| one flag without the other / geometry in metres ×100 / no listener on the spatial socket | startup error naming the problem |

Added to `protocol/run-suite.sh` as three `direction ·` cases.

### 8.4 Step 4 results — pi-bot on the feeder

`packages/voice-assistant/src/voice_assistant/adapters/core_feeder.py`
(stdlib, 6 tests) replaces `socat` + `bin/mic-capture` in pi-bot's
`bin/raneen-shell`: one `arecord -c 4` at 16 kHz, channel 0 to
`audio.sock`, all four to `spatial.sock`, cut from the same read. Capture
starts only once the core has connected to both, so frame 0 is frame 0 on
each. The old launcher and core are kept on the Pi as `*.bak-mono`.

- **Mono is now mic 0 alone**, as §4.1 says, where ALSA's plug layer used
  to mix the four. Watch transcription quality; the feeder could send the
  average instead without touching the core.
- **Resampling does not alias the board noise.** The Pi's
  `/etc/asound.conf` sets `rate_converter "samplerate"` (libsamplerate), and
  an idle 4-channel capture shows nothing at 2.9 kHz (where the 18.9 kHz
  tone would fold): 1.3× the band median. In-band coherence ch0–ch2 at
  idle: 0.24.
- **Something in the room hums at ~1.78–1.85 kHz** (30× the band median on
  ch0 at idle). Only matters if it ever reaches the VAD as speech.
- **CPU:** core ~62 % of one Pi 4 core in a quiet room (was ~56 %), feeder
  ~1 %, arecord ~1 %.
- Laptop, feeder + core paced to real time, fixtures as the "mic":
  `hotword` 90.0° / 225.0° at confidence 1.00 over 0–0.56 s ("alexa"),
  `ready` first.

## 9. Open questions

- **Where is "forward" on the robot?** Until the HAT is mounted,
  `forward_deg: 0` means mic 0's axis.
- **Running direction, or wake word only?** This spec does both; `voice`
  events are cheap and the robot will want to track a moving speaker.
- **Beamforming** (using the direction to clean the mono stream) is out of
  scope here, but this layout leaves room for it: it would be a shell change
  (send a beamformed channel instead of channel 0) or a core stage fed by the
  same `SpatialBus`.
- **Proposed decision record:** once step 3 lands, add **AD-24 — Direction
  of arrival: shell declares geometry, core computes, additive socket** to
  `docs/DECISIONS.md`, summarising §3.
