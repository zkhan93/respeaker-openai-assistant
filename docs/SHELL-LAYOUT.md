# Shell layout — one window, every platform

**Status:** agreed 2026-12-11. The target both desktop shells are built to:
`apps/raneen-linux` (GTK/libadwaita) and `apps/Raneen` (SwiftUI). **The Linux
layout is the model**: it was preferred in use, and it is the one with a home
screen.

**Why a document.** Two shells written in two languages drift by default —
the Mac grew Speakers, Wake Word and Recording while Linux grew Home and
Commands, and neither had the other's. The protocol has `protocol/README.md` and
a conformance suite to stop that; the windows had nothing. This is the
equivalent for what a person sees: when a pane changes on one platform, change
this and the other.

Platform idiom still wins **inside** a pane — a GTK switch row and a SwiftUI
toggle are the same setting. What must match is the **set of settings, their
names, their defaults, which pane they are in, and the argv they become**
(`apps/raneen-linux/src/config.rs` and `apps/Raneen/Sources/Raneen/HelperConfig.swift`
already promise the last one).

## The sidebar

Same order, same names, on both:

| # | Pane | What it decides |
| --- | --- | --- |
| 1 | **Home** | Nothing — it shows: status, how to start a turn, this session's transcripts with copy |
| 2 | **Dictation** | How a turn starts, how text arrives, what you see and hear |
| 3 | **Commands** | Voice commands (AD-26) |
| 4 | **Microphone** | Which input, its level, the desk mic |
| 5 | **Speakers** | Who is talking, and the voices learned |
| 6 | **Models** | Where speech becomes text: engine, language, the model catalogue |
| 7 | **Advanced** | Tuning: detection, wake words, publishing, the core itself |

## The panes

**1 · Home.** Status pill and title (ready, listening, transcribing, error);
the hint ("Hold ⌃⌥Space to talk" — per trigger); the latest transcript with a
copy button, and "Earlier" — this session's history, newest first; the problem
banner with its one fixing action (no model, core keeps stopping, …). Words
never appear in the floating indicator, only here.

**2 · Dictation.**
- *Shortcut* — the key and how to change it (Linux: the portal; Mac: the
  trigger-key choice, today only in the menu bar — it moves here too).
- *When to listen* — Hold the shortcut · Toggle · Whenever I speak · When I
  say a wake word (the last needs one chosen in Advanced).
- *Typing* — type at the cursor or keep in Raneen only; trailing space;
  keyboard access (Linux portal / Mac Accessibility).
- *Indicator* — floating indicator on/off and its style (Mac: the meter
  styles; Linux: the GNOME extension).
- *Sounds* — earcons on/off, volume, preview.
- *Background* — keep running when the window closes (Linux; the Mac is a
  menu-bar app and always does).

**3 · Commands.** As built on Linux (AD-26): listen for the command word;
command word (Hey Jarvis · Hey Mycroft · Alexa, downloaded on demand, pinned);
this computer's name for scripts (`RANEEN_MACHINE`); **Try** — heard, matched,
"it means… / Learn"; the commands file (open, reload, load errors); the command
list with phrases, learned phrases (deletable) and what each runs; the optional
LLM fallback (server URL, model). Scripts run with `sh -c`, slots in the
environment only.

**4 · Microphone.** The input device (system default first) with refresh;
the live level; close-between-turns where the platform offers it (AD-23);
**Desk mic** — netcam's network microphone (`netcam mic`) is an ordinary input,
so the pane names it when present and offers it in one click, and says how to
get it when absent. Raneen itself carries no network-audio code (AD-25 amended).

**5 · Speakers.** Identify who is speaking (off by default: ~125 MB, said so);
the voices learned — name, recordings, play the clip; **Learn a voice** (name,
then speak: `learn`); rename (`enroll`); improve (`learn` with the same name);
forget (`forget`); "Two voices keep merging / one voice keeps splitting" —
`--speaker-threshold`, labelled by consequence; window (2/4/6/8 s). The
CAM++ model downloads on demand, pinned like the others.

**6 · Models.** *Transcribe with* — this computer · a server (URL, model name,
fall back to the local model on failure); *Spoken language*; the catalogue —
English, every language, download/cancel/select, add your own ggml file (Mac),
the model folder.

**7 · Advanced.**
- *Detection* — detector (Silero · energy), silence before a turn ends,
  audio kept from before a turn, longest turn, confidence floor,
  "Use recommended" (per trigger).
- *Wake words* — which words to listen for (they are reported on the bus in
  every mode, and open turns only under "When I say a wake word"); threshold,
  patience, cooldown. The command word is chosen in Commands, not here.
- *Publishing* — publish audio and events over ZeroMQ: off · this computer
  only · anyone on my network; port.
- *The core* — what is running (engine · model), Restart Core, Show Log.

## The menu (tray on Linux, menu bar on the Mac)

Same items, same order:

1. Status (disabled text): Ready · Listening · Transcribing · Problem
2. Type at cursor ✓
3. Microphone ▸ (System default, then each input)
4. Open Raneen
5. Restart Core
6. Show Log
7. Quit

The Mac keeps its extra "Sound output ▸" (earcons follow the chosen output);
Linux follows the system output and has no such item.

## Defaults that must agree

Trigger hold; language `en`; silence 8 frames (25 under wake word); pre-roll 3
under hold, 10 otherwise; longest turn 30 s; confidence 0; detector Silero;
wake threshold 0.5, patience 1, cooldown 25; publishing off, port 5555;
speakers off, window 4 s, interval 2 s, gap 2 s, threshold 0.40; commands off,
command word Hey Jarvis.
