# Desk Mic — Design Spec

**Status:** proposed 2026-12-05. **Superseded 2026-12-11 by netcam**, which shares the Pi's mic as a system input — see the update at the end of `AD-25`. Kept for its reasoning. The decision is `AD-25`; where the
two differ, `DECISIONS.md` wins, and once a wire format lands it moves to
`protocol/README.md`, which then wins over both.
**Created:** 2026-12-05
**Target:** Pi shell (`packages/voice-assistant`) or the Rust core's publisher
(`crates/raneen-core/src/broadcast/`), and every desktop shell (`apps/Raneen`,
`apps/raneen-linux`, later Windows)
**Audience:** whoever implements it, with no prior context

---

## 1. What we want

One good microphone on the desk — the ReSpeaker 4-Mic Array on the Pi — that
feeds **whichever computer is in use**. A multi-machine desk (a laptop docked
with its lid closed, a Linux tower, a Windows box) should not need a working
microphone on every machine, and should not get worse dictation on the one
whose built-in mic happens to be poor or covered.

It is **optional**. The system microphone stays the default on every machine,
and a machine that never selects the desk mic behaves exactly as it does today.

What it is not: it does not remove the app from each machine. The hotkey and
the text insertion must happen on the machine you are typing into, so every
machine still runs its own shell. What goes away is the need for a working
microphone on each one.

## 2. The shape: a microphone you can pick

The desk mic is **one more entry in each app's microphone menu**, next to the
built-in mic and any USB headset:

```
  Microphone
    ● MacBook Pro Microphone
    ○ Jabra Evolve 65
    ○ Desk Mic (pi-bot)            ← new: frames from the network
```

Selecting it changes **where the shell's frames come from**, and nothing else.
The shell still writes PCM16 · 16 kHz · mono · 1280-sample frames into the
core's audio socket, the core still runs the trigger, VAD and STT locally, and
the protocol does not change.

That is `AD-16` applied unchanged: the platform layer owns devices, the core
takes bytes, and a microphone that happens to be on another machine is still a
device the platform layer owns. **The core never opens a network audio
source.**

```
  pi-bot (desk)                          each desktop
  ─────────────                          ────────────
  ReSpeaker ─ ALSA ─▶ PUB tcp :5555 ──┬─▶ shell: DeskMicSource ─▶ audio socket ─▶ raneen-core
                       topic b"pcm"   ├─▶ shell: DeskMicSource ─▶ …               (local STT)
                                      └─▶ …
```

### Why transcription stays on each desktop

The alternative is for the Pi to transcribe and send text, leaving each desktop
with only a hotkey-and-typing client. Rejected for now:

- A Pi 4B runs `base.en` slower than realtime. The desktops have Metal, a GPU,
  or at least a far faster CPU, and the large models are only a real choice
  there.
- Each machine keeps its own model, language, vocabulary and settings.
- The Pi stays a microphone. If it disappears, every desktop falls back to its
  own mic and keeps working; if it were the transcriber, every desktop would
  lose dictation with it.

Revisit if the Pi moves to remote STT anyway (`AD-18`) and a thin client turns
out to be what people want on machines they do not own.

## 3. What has to change on the Pi

The Pi already publishes audio over ZeroMQ (`broadcast/publisher.rs`, topic
`b"audio"`), but **that stream is gated by a voice detector**: it carries frames
only while someone is speaking, tagged by utterance, for the disk recorder.
Dictation cannot run on it:

- a held key needs the audio from the moment it goes down, speech or not;
- toggle mode ends a turn on *silence*, so the core has to receive the silence;
- speaker identification settles on its detector's `Stopped`, which needs
  silent frames too (`AD-23`, the silence-tail amendment).

So the desk mic needs **a second topic carrying every frame**, ungated:

```
b"pcm"   [header_json, pcm16_bytes]    {seq, ts, size}
```

- Same endpoint as the existing topics. ZeroMQ filters subscriptions on the
  publisher for TCP, so a topic nobody subscribes to costs nothing — the Pi
  sends `b"pcm"` only while some desktop has the desk mic selected.
- `seq` is a frame counter, so a subscriber can see a gap (dropped frames) and
  say so instead of transcribing audio with a hole in it.
- The existing `b"meta"` message already carries `sample_rate`, `channels`,
  `format`; a subscriber checks it and refuses a mismatch at startup, for the
  reason the contract gives: the failure mode of a mismatch is transcription
  that *almost* works.
- Bandwidth: 32 KB/s per stream. Latency on a LAN is a few milliseconds over
  the 80 ms a frame already takes.

Where it lives depends on step 12 of the roadmap (the Pi on the Rust core). If
that has landed, the topic belongs in `broadcast/publisher.rs`, fed from its own
`AudioBus` cursor, created before the ingest thread like every cursor
(`AD-19`). If it has not, it belongs in `voice_assistant/core/audio_broadcaster.py`.
Either way it is a `Consumer`, not a mode.

## 4. Which machine gets the words

**With push-to-talk, nothing needs deciding.** Every desktop with the desk mic
selected can subscribe at once. Only the machine where the key is pressed arms
a turn; the others receive frames their cores never transcribe. No machine
needs to know about any other.

**Wake word is the hard case**, and deliberately out of scope for the first
version. If several machines run a detector on the same stream, all of them
hear "hey raneen". Candidates, in order of preference:

1. The machine with the most recent keyboard or mouse input claims the turn.
   Each shell already knows this locally; the claim would be a small message
   on the Pi's event topic.
2. The Pi decides, using direction of arrival (`DIRECTION-SPEC.md`): the screen
   you are facing wins. Elegant, and needs a calibration of where each screen
   sits on the ring.
3. Only one machine at a time may run the wake word on the desk mic.

Until one of these is built, the desk mic is offered for keyed triggers only,
and a shell that selects it with `--trigger wakeword` says why it will not.

## 5. Security and privacy

`b"pcm"` is **the room's audio, continuously, on the LAN**. That is a
materially different posture from push-to-talk on a laptop, and the defaults
have to reflect it:

- **Encrypt it.** CurveZMQ (built into libzmq) with a per-desk keypair, or
  bind the publisher only to a WireGuard/Tailscale interface. Plain TCP on a
  shared network is not acceptable for a stream that is always available.
- **Subscribers connect out to the Pi.** That keeps macOS from showing its
  "accept incoming network connections?" prompt — it only appears for a
  process that listens — which is the reason `sidecar.py` gives for a pipe over
  ZMQ on the desktop.
- **The Pi shows when it is being listened to.** The LED ring already has the
  vocabulary; a subscribed `b"pcm"` is a state worth a light, for the same
  reason `AD-23` exists on the Mac.
- **Each shell shows the source.** The menu bar or tray says "Desk Mic" while
  it is selected, and the microphone-open rule (`AD-23`) applies to the
  *subscription*: a keyed trigger subscribes on key-down and unsubscribes when
  the turn closes, so the Pi is only sending while someone is dictating.

## 6. Failure behaviour

- **Pi unreachable at selection, or the stream stalls** (no frame for ~500 ms
  while armed): fall back to the system microphone, tell the user in the menu
  or tray, and keep retrying the desk mic in the background. Never arm a turn
  that hears nothing.
- **A gap in `seq`:** log it with the size of the gap. Mid-turn, the core still
  gets every frame that arrived; inserting silence for the missing ones keeps
  the timeline honest for the speaker consumer.
- **Format mismatch in `b"meta"`:** refuse the source at selection, with the
  reason.

## 7. Steps

Each is independently shippable.

0. **Measure.** Pi → laptop round-trip over the real LAN and Wi-Fi, frames
   dropped per hour, CPU on the Pi for an extra ungated topic.
1. **The topic.** `b"pcm"` on the Pi, a conformance case for its header and
   framing in `protocol/`, and a line in `protocol/README.md`'s ZeroMQ
   section. `tools/zmq-watch` learns to summarise it.
2. **Encryption.** CurveZMQ keys, generated on the Pi, copied to each desktop.
3. **macOS shell.** `DeskMicSource` beside `AudioCapture`, an entry in the
   microphone menu, the fallback, the source in the menu bar.
4. **Linux shell.** The same source in `apps/raneen-linux`.
5. **Wake word arbitration** (§4), only once somebody wants it.

## 8. Open questions

| # | Question | Lean |
| --- | --- | --- |
| 1 | Discovery: type the Pi's address, or mDNS/DNS-SD? | Address first; `_raneen-mic._tcp` later |
| 2 | Mono beam or raw channel? | Whatever the Pi feeds its own core — later the beamformed signal from `DIRECTION-SPEC.md` step 6, which is *better* than any laptop mic |
| 3 | Opus instead of PCM16 on Wi-Fi? | No until a measurement says Wi-Fi drops frames; PCM16 has no codec to version |
| 4 | Basar (vision) on the same Pi publishing the same way? | Plausibly the same pattern — a sense is a publisher, each machine a subscriber — but no decision here |
