# Raneen for Linux

The GTK shell around `raneen-core`, the Linux counterpart of `apps/Raneen`.
Hold a shortcut, speak, and the words are typed into the window you are
working in, transcribed on this computer.

Why it is shaped this way (Rust, GTK4 + libadwaita, portals, the core as a
child process) is **AD-24** in [docs/DECISIONS.md](../../docs/DECISIONS.md).
The short version is that the shell owns the hardware and the person, the core
owns turning sound into text, and the two talk over the same protocol the Mac
app uses ([protocol/README.md](../../protocol/README.md)).

## Install a release

Download `raneen_<version>-1_amd64.deb` (or `_arm64`) from the GitHub release:

```bash
sudo apt install ./raneen_*_amd64.deb
```

`apt` pulls in GTK, libadwaita and GStreamer. If you previously ran
`make install`, run `make uninstall` first. Otherwise the copy in `~/.local`
wins: its launcher overrides the package's (same app id), `~/.local/bin` comes
first on `PATH`, and you get the old build, which is what made a fresh 0.6.0
install report 0.1.0 in About. `raneen --version` says which one you are
running (the dev copy predates the flag). `make uninstall` leaves the indicator
extension enabled when the package provides it.

To build the same package yourself, run `make deb`. It builds the core once per
x86-64 level, so the first build takes a while. `docs/RELEASING.md` explains why.

## Build and run

Needs the GTK4, libadwaita and GStreamer development headers:

```bash
sudo apt install libgtk-4-dev libadwaita-1-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
```

Then, from this directory:

```bash
make install    # builds the core and the shell, installs under ~/.local
```

Launch **Raneen** from the app grid. The first build takes minutes, because
whisper.cpp compiles from source; later builds take seconds.

`make run` runs it from the build tree with logs in the terminal. The shortcut
portal identifies apps by their installed `.desktop` file, so install once even
if you mostly use `make run`.

## First run

1. **Download a model.** The banner offers Base · English (60 MB). Models go
   to `~/.cache/raneen/models`, the same folder and catalogue the Mac uses.
2. **Allow the shortcut.** GNOME asks once to let Raneen use
   Ctrl + Super + Space. You can pick a different key in that dialog, or
   later under Dictation › Change….
3. **Allow typing.** Dictation › Keyboard access › Allow. GNOME asks once,
   and Raneen remembers the grant.
4. **Log out and back in once** so GNOME loads the floating indicator
   extension that `make install` put in place. Dictation › On-screen indicator
   tells you whether it is running.

To change the shortcut, use Dictation › Change…. On GNOME this opens Settings ›
Keyboard › View and Customize Shortcuts, where Raneen is listed. GNOME's portal
has no in-app dialog for it.

## What the window shows

| Pane | |
| --- | --- |
| Home | Status (ready, listening, transcribing), the shortcut, and this session's transcripts, with copy buttons |
| Dictation | Shortcut, trigger mode, typing, the floating indicator, start/stop sounds, timing, keep running in the background |
| Microphone | Input device and a live level meter. The microphone is open only while Raneen is listening (AD-23) |
| Models | The pinned catalogue (AD-21): download, cancel, and choose a model. Every download is checked against its SHA-256 |

The tray icon (StatusNotifierItem) shows the same states. Ubuntu shows it out
of the box. Plain GNOME needs the AppIndicator extension, so the window can do
everything the tray can.

## Differences from the Mac

These are platform limits, explained in AD-24:

- **The shortcut is a key combination, not a single bare modifier key.**
  Wayland portals bind combinations.
- **The floating pill is drawn by a GNOME Shell extension**
  (`gnome-extension/`), not by the app. GNOME does not let an app keep a
  window on top, and a window that took focus would receive the typed text.
  The extension only draws what the app tells it. Without it, the tray icon,
  the sounds and the window still show every state.
- **Typing sends key symbols through your keyboard layout.** Curly quotes,
  dashes and ellipses are replaced with plain ones when the layout has no key
  for them.

## Looking at it

To see the window without a microphone, a model, or any permission dialog:

```bash
make preview                               # sample content, no side effects
./target/release/raneen --demo --no-core --no-portals --page models
```

To render it headless (this is how the window was reviewed during
development), use GTK's Broadway backend and a browser:

```bash
gtk4-broadwayd :7 &
GDK_BACKEND=broadway BROADWAY_DISPLAY=:7 ./target/release/raneen --demo --no-core --no-portals
# open http://127.0.0.1:8087
```

Add `ADW_DEBUG_COLOR_SCHEME=prefer-dark` to see dark mode.

## Files

| | |
| --- | --- |
| `~/.config/raneen/settings.json` | settings (the analogue of the Mac's `raneen.*` defaults) |
| `~/.cache/raneen/models/` | whisper models, shared with the core's own default search |
| `~/.local/state/raneen/core.log` | the core's stderr for the current run |
| `$XDG_RUNTIME_DIR/raneen-<pid>.sock` | the audio socket, while running |

`RANEEN_HELPER` overrides which core binary is spawned, and `RANEEN_MODEL_DIR`
overrides where models are kept. Both work the same way as on the Mac.

## Source

| | |
| --- | --- |
| `src/app.rs` | the controller: one message queue, all state, the microphone and turn policy |
| `src/window.rs` | the libadwaita window and the orb |
| `src/helper.rs` | spawning the core, the audio socket, choosing a per-CPU core binary |
| `src/audio.rs` | GStreamer capture, 80 ms framing, the silence tail, earcons |
| `src/portal.rs` | GlobalShortcuts and RemoteDesktop, keysym mapping |
| `src/tray.rs` | the StatusNotifierItem |
| `src/indicator.rs`, `gnome-extension/` | the floating pill: a D-Bus signal from the app, drawn by a shell extension |
| `src/config.rs` | settings and the argv they become, kept in step with `HelperConfig.swift` |
| `src/catalog.rs`, `src/download.rs` | the model catalogue and verified downloads |
