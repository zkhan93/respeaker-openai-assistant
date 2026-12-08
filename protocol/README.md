# The helper protocol

**This directory is owned by no toolchain.** It holds the wire contract, the
audio that proves it, and the harness that checks any implementation against it.

That is the point. There are two implementations of this protocol — Rust
(`crates/raneen-core`) and Python (`packages/voice-desktop`) — and the only
thing that can hold both honest is a spec and a harness that belong to neither.
The spec used to live in a docstring inside one of them, which made the newer
implementation a guess at the older one's behaviour.

---

## The contract

A helper is a **child process of a platform shell** (`AD-15`). The shell owns the
microphone and the UI; the helper turns sound into text.

```
shell ──── commands (newline JSON, stdin) ────▶ helper
shell ──── PCM16 frames (AF_UNIX socket) ────▶ helper
shell ──── N-channel PCM16 (2nd socket) ─────▶ helper   optional — "Spatial audio"
shell ◀─── events   (newline JSON, stdout) ──── helper
shell ◀─── diagnostics (stderr) ──────────────  helper
```

**stdout carries protocol, not prose.** Anything printed there that is not a JSON
line corrupts the stream. Every log, warning and stack trace goes to stderr, which
the shell is expected to capture — it is where a crash will explain itself.

### Commands — shell → helper

| Command | Meaning |
| --- | --- |
| `{"cmd":"arm"}` | open a turn |
| `{"cmd":"disarm"}` | close the open turn |
| `{"cmd":"toggle"}` | arm if idle, disarm if armed |
| `{"cmd":"ping"}` | liveness check → `pong` |
| `{"cmd":"speakers"}` | list known voices → `speakers` |
| `{"cmd":"learn","name":"Zeeshan"}` | the next few seconds of speech are this person; no `name` cancels |
| `{"cmd":"enroll","speaker":"speaker_0","name":"Zeeshan"}` | rename a voice already in the registry |
| `{"cmd":"forget","speaker":"speaker_0"}` | forget a voice; the id is never reused |
| `{"cmd":"try"}` | open one command turn now, no wake word; its answer is a trial → `command` \| `command_unmatched` |
| `{"cmd":"commands"}` | list the commands → `commands` |
| `{"cmd":"teach","command":"media_next","text":"skip this song"}` | that sentence means this command; its shape is learned → `commands` |
| `{"cmd":"unlearn","command":"media_next","phrase":"skip this song"}` | forget a learned shape → `commands` |
| `{"cmd":"quit"}` | orderly shutdown |

An unknown command must be answered with an `error` event, never ignored — a
shell built against a newer protocol should find out.

**EOF on stdin means the shell died, and the helper must exit.** This is the
lifecycle guarantee a pipe buys and a socket does not.

### Events — helper → shell

| Event | Fields |
| --- | --- |
| `ready` | `engine`, `model`, `sample_rate`, `audio{sample_rate,channels,sample_width,chunk_size}`, `capture` = `"host"` \| `"helper"`, `spatial{channels,sample_rate,geometry}` *only when direction is on* |
| `state` | `pattern` — `armed` \| `listen` \| `think` \| `disarmed` \| `off` \| `error` |
| `partial` | `text` — provisional, revised by later partials, superseded by `transcript` |
| `transcript` | `text` |
| `level` | `peak` (0–32767), `rms` (4 per frame) |
| `error` | `message` |
| `speaker_identified` | `speaker`, `name` (nullable), `score`, `settled`, `started_at`, `ended_at` |
| `speakers` | `speakers[]` of `{id, name, samples, clip}` |
| `direction` | `azimuth`, `confidence`, `trigger` = `"hotword"` \| `"voice"`, `settled`, `started_at`, `ended_at` |
| `command` | `name`, `slots{}`, `text`, `via` = `phrase` \| `learned` \| `fuzzy` \| `llm`, `shape`, `trial` |
| `command_unmatched` | `text`, `reason` = `no_speech` \| `no_match` \| `ambiguous` \| `missing_slot` \| `invalid_slot`, `detail`, `shape`, `trial` |
| `commands` | `commands[]` of `{name, description, phrases[], learned[], slots{}}`, `error` (nullable), `word`, `fallback` |
| `pong` | `armed` |
| `bye` | — sent last |

**Ordering matters.** A turn is `armed`/`listen` → `think` → `transcript` →
`disarmed`/`off`. Publishing the closing state before `think` flashes the
indicator backwards; publishing none at all leaves it stuck lit. Both have
happened — see [LEARNINGS.md](../docs/LEARNINGS.md).

**`partial` is additive and optional.** Only a streaming engine emits it, and
a host that ignores the line behaves exactly as one that never saw it — Raneen
needed no change when it was introduced. Two rules for anyone consuming it:

* **Never treat a partial as the transcript.** It is what the engine could see
  so far; the final decode also sees the tail, and for whisper the tail changes
  the beginning. Text that lands in a document comes from `transcript`, always.
* Partials are unfiltered. Confidence gating and non-speech-marker rejection
  apply to the final only, because filtering provisional text would make a live
  caption stutter for no benefit.

`ready.engine` names which engine is answering — `whisper-rs` for the local
model, `openai-api@<host>` for a remote service, `openai-api@<host>+whisper-rs`
when a local fallback is armed behind it. It is the fastest way to tell what is
actually transcribing when a remote setup misbehaves.

**`speaker_identified` is additive and optional**, like `partial`. It arrives
*continuously* while someone talks — every couple of seconds, not once per turn
— because a room has people interrupting and handing over mid-sentence. `settled`
separates a running answer from the final one for a stretch of speech; a consumer
wanting one line per speaker filters on it.

**Every speaker command answers with the full roster**, including one that
failed. `enroll` and `forget` act on another thread, so their errors cannot be
returned to the caller — and a host told nothing would show a deletion that
never happened. Replying with the truth means the host converges either way, and
needs no follow-up query.

`speaker` is an id the core invented (`speaker_0`), not a person. **Naming is the
host's job** — only it knows that voice is Zeeshan — which is what `enroll` is
for, and it is the protocol's first *stateful* command. Speech shorter than the
identification window produces no event at all rather than a bad guess.

**A voice nobody recognises is reported as `unknown`, not enrolled.** That is
the default, and it is the correction to an earlier design in which an
unmatched voiceprint became a new profile. A failed match means either a new
person *or* a poor recording of somebody already enrolled, and nothing in the
audio distinguishes them — so assuming "new person" fills the registry with
fragments of one voice, and each fragment makes the next match more ambiguous.
One user's registry reached 180 profiles this way.

`unknown` is reserved and can never be a profile id, which are always
`speaker_N`. **Reporting it matters as much as not storing it**: going quiet
would be indistinguishable from nobody having spoken, and "somebody spoke here
and we cannot say who" is a perfectly good thing to write against a transcript.

People enter the registry through `learn`, which attaches the next few seconds
of speech to a name. Repeating it with the same name adds a sample to that
profile rather than creating a second — the cheapest way to make recognition
more reliable, since each sample averages another few seconds into the centroid.
`--speaker-discover` restores automatic creation for a host that wants it.

**Silence still has meanings of its own.** No event at all arrives when nobody
spoke long enough to fill a window, or when two profiles fit equally well. A
host should carry the last identity forward, not clear it.

That last case is the important one. **A `settled: false` event only ever names
somebody already known.** A running answer is a guess taken from the middle of
someone's speech, before the stretch is over; it was always barred from teaching
a profile for that reason, and it is now equally barred from creating one. The
consequence is deliberate: the first time a voice is ever heard, identity arrives
only when they stop talking. Letting the guess create profiles produced 180 of
them from one household — every couple of seconds of unmatched speech became a
permanent person, and each duplicate made the next one likelier.

**`started_at` and `ended_at` are seconds of audio since the helper began
ingesting, not wall clock.** Events are asynchronous, so the moment a host
*reads* a line says nothing about when the speech in it happened — which makes a
receive timestamp useless for the thing this field exists for: putting a name
against a stretch of transcript.

They describe the **run of speech**, not the voiceprint. The voiceprint is only
its most recent few seconds; the run is everything the person has said since
they started, including pauses shorter than `--speaker-gap`. So `started_at`
answers "when did this person start talking", which is the question, and it
moves backwards through a conversation only when somebody new begins.

**`direction` is additive and optional**, like `partial` and
`speaker_identified`, and exists only when the shell sent spatial audio (below)
— `ready.spatial` says so at the handshake, so a host knows whether to expect
it. It is where the sound came from, not what to do about it: the LED ring
points, a robot turns, and neither is the helper's business.

* `azimuth` — degrees in `[0, 360)`, in the geometry file's frame (from +x
  towards +y), less its `forward_deg`. So 0 is "forward" on whatever the
  array is mounted on; for the ReSpeaker file, 0 is LED 0 and LED *k* is at
  *k*·30°. Planar arrays only: no elevation.
* `confidence` — `0`–`1`, how sharp the correlation peak was. **Below ~0.3,
  ignore it** — that is a room answering, not a person.
* `trigger: "hotword"` — computed over the wake word, published *after*
  `hotword_detected` (a few ms) rather than as a field on it, so direction
  never delays the wake word for anyone. `trigger: "voice"` — running
  estimates while someone keeps talking, for a consumer that tracks.
* `settled` — `true` on the last estimate for a stretch of speech, as in
  `speaker_identified`. `started_at` / `ended_at` — the audio the estimate
  covers, in the same seconds-of-audio clock as `speaker_identified`.

`clip` is a **local filesystem path** to a few seconds of WAV: the audio that
created that profile. It exists so a human can hear a voice and put a name to
it, because `speaker_3 · 4 recordings` identifies nobody. It is `null` when
voiceprints are not being persisted, and `forget` deletes the file along with
the profile. Deliberately absent from the ZeroMQ form of this event — a consumer
on another machine cannot open the path and would learn only where the user's
home directory is.

### Voice commands — optional (`AD-26`)

With `--commands FILE`, a **command turn** is a turn whose text goes to a
matcher instead of into a document. It is opened by the command word
(`--command-word`, one of the loaded `--wake-word`s) under **any** trigger —
under `hold` the key still dictates and the word issues commands — or by the
host's `try`. It closes on its own silence counter, never on the key.

A command turn emits **either `command` or `command_unmatched`, and never
`transcript`.** A host types transcripts; a command turn that produced one would
put "switch to linux" into whatever document had focus. Its states are
`listen` → `think` → the answer → the idle state (`disarmed` under `hold`, `off`
otherwise), in that order, like a dictation turn.

**`trial: true` means a host must not act.** It marks the answer to `try`: the
Try screen showing what a sentence matched. Running the script there would make
testing a command the same as issuing it.

`via` says how it was recognised: `phrase` and `learned` are an exact shape,
`fuzzy` a known shape plus one harmless word (never a negation), `llm` the
optional fallback (`--command-llm`), whose answer is learned so the same shape
is free next time. `shape` is the sentence as the matcher saw it —
`switch {devices} to {target}` — which is what `teach` and `unlearn` deal in.

`command_unmatched` is published rather than dropped so a host can show what
was heard and close its indicator. `ambiguous` means two commands fit and none
was chosen; `missing_slot` means the command was clear but a value it needs was
not *heard* — values come only from the file's words, and are never guessed.

#### The commands file

```json
{
  "commands": [
    {
      "name": "kvm_switch",
      "description": "optional; helps the LLM fallback",
      "phrases": ["switch {devices} to {target}", "switch to {target}"],
      "slots": {
        "devices": {
          "many": true,
          "default": ["keyboard", "mouse", "left_monitor", "right_monitor"],
          "values": {"keyboard": ["key board"], "mouse": [],
                     "right_monitor": ["right screen", "right desktop"]},
          "groups": {"everything": ["keyboard", "mouse", "left_monitor", "right_monitor"]}
        },
        "target": {"values": {"linux": ["tower"], "mac": ["laptop", "macbook"]}}
      },
      "run": "~/.config/raneen/scripts/kvm-switch.sh"
    },
    {"name": "volume_set", "phrases": ["volume to {level}"],
     "slots": {"level": {"type": "number"}}}
  ]
}
```

* A value's own name is always one of its words (`right_monitor` → "right
  monitor"); the list adds others, including mishearings the Try screen
  surfaces ("lennox").
* A slot with no `default` is required: a phrase that never says it is a load
  error, and a sentence that never says it matches nothing.
* A phrase may name values literally — "move the right screen to the mac" — and
  still covers every combination: its shape is `move {devices} to {target}`.
* **Load-time errors, all reported at once:** two commands with one shape, one
  word naming two values, a required slot a phrase never says, a placeholder for
  a slot the command lacks. A file that fails to load disables commands and
  says why (`error` event, and `commands.error`); dictation is unaffected.
* `run` is ignored by the core. It is the **shell's** field — what to execute
  on `command` — kept in the same file so one file describes a command.
* Learned shapes live beside it, `commands.learned.json`, written by the core.
  A learned shape the file now contradicts is dropped with a warning: the file a
  person wrote wins over what the machine learned.

`raneen-core commands check FILE` validates a file and prints every shape;
`raneen-core commands match FILE "sentence"` runs sentences through it with no
audio.

### Audio

**PCM16 · 16 kHz · mono · 1280-sample (80 ms) frames**, over an AF_UNIX socket
the shell listens on and the helper connects to.

The format is fixed by the contract, not negotiated. A mismatch must be a startup
error, because the failure mode otherwise is transcription that *almost* works —
the worst class of bug to chase.

Transport choices that look equivalent and are not:

- **TCP** — macOS prompts the user to allow incoming connections on every launch.
- **Named FIFO** — a blocking open waits for the peer; a non-blocking one reports
  EOF *before* the writer arrives, indistinguishable from a real disconnect.
- **base64 in the control stream** — puts a high-rate binary stream into a
  line-oriented channel a human reads while debugging.

A frame straddling two socket reads is normal. Re-blocking to exactly 1280
samples is the helper's job.

### Spatial audio — optional

A shell whose microphone is an **array** can also send every channel, so the
helper can say where speech came from (`direction`). Design and the reasons
for it: [DIRECTION-SPEC.md](../docs/DIRECTION-SPEC.md).

```
helper serve … --audio-socket A --spatial-socket B --mic-geometry array.json
```

- **The mono socket does not change**, byte for byte. Spatial audio is an
  extra observation on a second socket, never a replacement: a helper
  without direction, or a shell without an array, behaves exactly as before.
- **PCM16 · 16 kHz · N channels interleaved**, N and the channel order
  coming from the geometry file. Same 80 ms frames (1280 samples × N), same
  re-blocking rule. 16 kHz was measured to be enough (DIRECTION-SPEC §8.1).
- **Sample-aligned with the mono socket.** The shell writes both from the
  same capture buffer — mono is normally channel 0 — so frame *n* on one is
  frame *n* on the other. The helper pairs them **by frame count, never by
  arrival time**.
- **Never back-pressures the mono path.** If spatial processing falls
  behind, it drops spatial frames; transcription must not notice.
- **Geometry is the shell's data, not the helper's knowledge** — mic
  positions depend on the board *and how it is mounted*:

  ```json
  {"id": "respeaker-4mic",
   "mics": [[-0.02874, 0.02874], [0.02874, 0.02874], [0.02874, -0.02874], [-0.02874, -0.02874]],
   "forward_deg": 0, "speed_of_sound": 343.0}
  ```

  `mics` in metres, in channel order; unknown keys (such as `notes`) are
  ignored. The measured ReSpeaker file is
  `packages/voice-assistant/config/mic-arrays/respeaker-4mic.json`.

---

## The harness

`conform.py` drives **any** implementation through one turn and reports what came
back. It speaks the protocol rather than either language, which is what lets it
check both.

```bash
# Rust
python3 protocol/conform.py --wav protocol/fixtures/spike.wav --quiet \
  --helper "crates/raneen-core/target/release/raneen-core serve {model} --audio-socket {socket}" \
  --model ~/.cache/raneen/models/ggml-base.en-q5_1.bin

# Python
python3 protocol/conform.py --wav protocol/fixtures/spike.wav --quiet --settle 8 \
  --helper "voice-desktop serve --model base.en --no-sound --audio-socket {socket}"
```

`{socket}` and `{model}` are substituted. Exit status is 0 when the turn
completed: `ready`, at least one transcript, levels seen, and a clean exit.

Direction is checked the same way: `--spatial-wav` serves a multichannel
fixture on `{spatial_socket}` in lockstep with the mono socket (which gets its
channel 0), and `--expect-azimuth` judges the `direction` events. A helper
whose `ready` has no `spatial` is reported as skipped, unless
`--require-spatial` makes that a failure.

```bash
python3 protocol/conform.py --spatial-wav protocol/fixtures/direction-225.wav \
  --no-arm --expect-azimuth 225 --helper "… --audio-socket {socket} \
  --spatial-socket {spatial_socket} --mic-geometry …/respeaker-4mic.json"
```

It has already earned its keep — on its first run against both helpers it caught
the Python one missing the first ~320 ms of a stream while its pipeline warmed up,
which no single-implementation test could have surfaced.

---

## Fixtures

| File | What it proves |
| --- | --- |
| `spike.wav` | 5.8 s, one sentence. The baseline. Also the tail-padding case — it ends *on speech*, which is where whisper.cpp drops the last word. |
| `two-sentences.wav` | Two sentences with a 1.5 s gap. VAD segmentation: should yield **two** transcripts and two `listen` states, with no hotkey. Also the speaker suite's strongest case — **one voice must stay one person** across both, and the second turn's running answer must recognise the profile the first one created. Being synthetic costs nothing here: it compares a voice with *itself*. |
| `noise-then-speech.wav` | Door slam → rattling keys → one sentence. Detector quality: Silero opens **1** turn, energy opens **3**. |
| `two-speakers.wav` | Two voices, a gap between them. Pins that identification runs *continuously* (several events per file) and that switching it on leaves dictation alone. **It does not pin that the two are told apart** — the audio is synthesised and CAM++ is trained on real recordings, so that would test the window length, not the code. |
| `speaker-a.wav`, `speaker-b.wav` | One utterance each, same words, different synthetic voices. Feed the identifier without the protocol. |
| `wake-word.wav` | "alexa" then a sentence. The wake word opens the turn and the **VAD closes it**, so one transcript proves both halves of AD-12's split boundary. **Its speech starts at sample 0, deliberately** — no lead-in, because that is what caught the segment cursor being created after the ingest thread and losing the first two frames of every run. Any leading silence hides that bug. |

| `direction-90.wav`, `direction-225.wav` | `wake-word.wav` arriving from exactly 90° / 225°, as 4 channels on the measured ReSpeaker geometry, 25° above the board. **Generated**, by `tools/make-direction-fixture.py` — a recording cannot know its own azimuth to better than ±20°. Carries the board's measured noise: common-mode above 4 kHz, which drags an estimator that does not band-limit to 0 delay (half the frames, measured). 90° faces an edge of the square, 225° a mic; together they catch a swapped or mirrored channel order. Channel 0 is the mono stream. |

Committed as WAVs rather than generated, because `say` is macOS-only and its
output varies by installed voice — a fixture that differs per machine cannot pin
a regression.

All fixtures are 16 kHz PCM16, matching the contract exactly — mono, except
the `direction-*` ones, which are what the spatial socket carries. Those two
are generated deterministically (seeded noise), and
`make-direction-fixture.py --check` confirms the committed bytes still match
a fresh render, so they cannot drift the way `say` output would.

---

## Stand-in services — `doubles/`

Fake servers, so the remote and streaming engines are testable with **no
network, no API key and no GPU box** — which is what lets them run in CI —
and a fake helper, so the harness itself is tested before any core implements
what it checks.

| | Speaks | Checks |
| --- | --- | --- |
| `doubles/fake-stt-server.py` | `POST /v1/audio/transcriptions` | multipart framing, WAV container, declared sample rate, that no key is demanded |
| `doubles/fake-spatial-helper.py` | the helper side of the spatial socket | that conform.py sends both sockets in lockstep and that spatial channel 0 equals mono, byte for byte. It reports whatever azimuth it is told — it tests the harness, not direction |
| `doubles/fake-realtime-server.py` | OpenAI Realtime over WebSocket | upgrade handshake, `session.update` (including `turn_detection: null`), base64 PCM16 appends, commit — then answers with deltas so `partial` gets exercised |

Both are stdlib only. `fake-realtime-server.py` implements just enough of
RFC 6455 to serve one client, and asserts the RFC's own worked example for
`Sec-WebSocket-Accept` at startup: a wrong magic GUID otherwise surfaces as a
key mismatch reported *by the client*, which reads like a bug in the code under
test rather than in the fixture. It cost an hour once.
