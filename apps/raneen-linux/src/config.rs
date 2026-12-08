//! The shell's settings, and the argv they become.
//!
//! The Linux analogue of the Mac app's `SettingsStore` (UserDefaults under
//! `raneen.*`) plus `HelperConfig`. Settings are applied the way AD-15 says
//! they are on every shell: by relaunching the core with new argv. There is no
//! "set" command in the protocol, and that is deliberate — a core whose
//! configuration is its command line can be reproduced from one log line.
//!
//! **The argv must stay in step with `apps/Raneen/Sources/Raneen/HelperConfig.swift`.**
//! Two shells building different command lines for the same setting is how one
//! platform ends up with a pre-roll the other does not. The recommended values
//! below are copied from there, with the reason they have those values.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// What opens a turn. Mirrors `TriggerMode` in the Mac app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    /// The shortcut is held for the length of the turn.
    Hold,
    /// The shortcut starts a turn; the voice detector or the shortcut ends it.
    Toggle,
    /// Speech opens the turn; no key at all.
    Vad,
}

impl Trigger {
    pub const ALL: [Trigger; 3] = [Trigger::Hold, Trigger::Toggle, Trigger::Vad];

    pub fn flag(self) -> &'static str {
        match self {
            Trigger::Hold => "hold",
            Trigger::Toggle => "toggle",
            Trigger::Vad => "vad",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Trigger::Hold => "Hold the shortcut to talk",
            Trigger::Toggle => "Press to start, pause to stop",
            Trigger::Vad => "Whenever I speak",
        }
    }

    /// Whether the shortcut does anything in this mode.
    pub fn uses_shortcut(self) -> bool {
        !matches!(self, Trigger::Vad)
    }

    /// Consecutive silent 80 ms frames that end a turn.
    ///
    /// 8 frames is 640 ms. Under `hold` it only matters to the speaker
    /// consumer (the key ends the turn), and under `toggle`/`vad` it is the
    /// pause that ends a sentence — long enough to breathe, short enough that
    /// the text arrives while you are still looking at the cursor.
    pub fn recommended_silence_frames(self) -> u32 {
        8
    }

    /// Frames of audio from before the turn opened that the engine also gets.
    ///
    /// Short under `hold`: the key press is an exact instant, and since AD-23
    /// the microphone opens on it, so there is little before it to keep.
    /// Longer when sound opens the turn, because the detector only fires once
    /// the first syllable is already under way.
    pub fn recommended_pre_roll_frames(self) -> u32 {
        match self {
            Trigger::Hold => 3,
            Trigger::Toggle | Trigger::Vad => 10,
        }
    }
}

/// How a transcript reaches the focused application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Insertion {
    /// Typed through the RemoteDesktop portal's keyboard.
    Type,
    /// Not inserted anywhere: the transcript only appears in the window,
    /// where it can be copied. For trying Raneen out before granting the
    /// keyboard permission.
    Off,
}

/// Every setting the shell persists.
///
/// `#[serde(default)]` on the struct means a settings file written by an older
/// build — missing a field added since — loads with that field's default
/// rather than failing and resetting everything else.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub trigger: Trigger,
    /// A catalogue filename (`ggml-base.en-q5_1.bin`) in the models directory.
    pub model: String,
    /// ISO 639-1, or `auto`. Ignored by `.en` models.
    pub language: String,
    pub insertion: Insertion,
    /// Append a space after each transcript, so consecutive turns do not run
    /// into each other.
    pub trailing_space: bool,
    pub earcons: bool,
    /// 0.0–1.0. The Mac default is 0.15: earcons play into a live microphone.
    pub earcon_volume: f64,
    /// A GStreamer device display name, or empty for the system default.
    pub input_device: String,
    pub silence_frames: u32,
    pub pre_roll_frames: u32,
    pub max_seconds: f64,
    /// RemoteDesktop portal restore token, so GNOME asks for keyboard access
    /// once rather than at every launch.
    pub remote_desktop_token: Option<String>,
    /// Tell the GNOME Shell extension to show the floating pill.
    pub floating_indicator: bool,
    /// Close to the tray rather than quit. The tray is not on every desktop
    /// (plain GNOME needs an extension), so this is the user's call.
    pub run_in_background: bool,
    /// Voice commands (AD-26): listen for the command word. Off by default —
    /// it keeps the microphone open, which nothing else here does under
    /// `hold`.
    pub commands_enabled: bool,
    /// The wake word that opens a command turn: a `commands::WAKE_WORDS` name.
    pub command_word: String,
    /// What scripts see as `$RANEEN_MACHINE`, so one commands file on every
    /// computer can act differently on each. Empty means the hostname.
    pub machine_name: String,
    /// Optional fallback for sentences no phrase fits: an OpenAI-compatible
    /// base URL and model. Empty means none.
    pub command_llm_url: String,
    pub command_llm_model: String,
}

/// What the core needs to run commands, resolved by the caller: whether the
/// files exist is not a settings question.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandArgs {
    pub file: String,
    /// The classifier's path and its name, when the command word is installed.
    pub word: Option<(String, String)>,
}

impl Default for Settings {
    fn default() -> Self {
        let trigger = Trigger::Hold;
        Settings {
            trigger,
            model: crate::catalog::DEFAULT_MODEL.to_string(),
            language: "en".to_string(),
            insertion: Insertion::Type,
            trailing_space: true,
            earcons: true,
            earcon_volume: 0.15,
            input_device: String::new(),
            silence_frames: trigger.recommended_silence_frames(),
            pre_roll_frames: trigger.recommended_pre_roll_frames(),
            max_seconds: 30.0,
            remote_desktop_token: None,
            run_in_background: true,
            floating_indicator: true,
            commands_enabled: false,
            command_word: "hey_jarvis".to_string(),
            machine_name: String::new(),
            command_llm_url: String::new(),
            command_llm_model: String::new(),
        }
    }
}

impl Settings {
    /// `$XDG_CONFIG_HOME/raneen/settings.json`.
    pub fn path() -> PathBuf {
        gtk::glib::user_config_dir()
            .join("raneen")
            .join("settings.json")
    }

    /// Load, falling back to defaults on a missing or unreadable file. A
    /// corrupt file is logged and left in place rather than overwritten, so
    /// a hand edit with a typo is not silently thrown away.
    pub fn load() -> Settings {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(settings) => settings,
                Err(err) => {
                    eprintln!("raneen: ignoring {}: {err}", path.display());
                    Settings::default()
                }
            },
            Err(_) => Settings::default(),
        }
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Write-then-rename, so a crash mid-write cannot leave half a file.
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self).expect("settings serialise");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// Switching trigger resets the two values whose right answer depends on
    /// it — the Mac's settings window does the same.
    pub fn set_trigger(&mut self, trigger: Trigger) {
        self.trigger = trigger;
        self.silence_frames = trigger.recommended_silence_frames();
        self.pre_roll_frames = trigger.recommended_pre_roll_frames();
    }

    /// The `serve` argv for these settings. `model_path` is resolved by the
    /// caller, because whether the file exists is not a settings question.
    pub fn argv(
        &self,
        model_path: Option<&str>,
        audio_socket: &str,
        commands: Option<&CommandArgs>,
    ) -> Vec<String> {
        let mut args = vec!["serve".to_string()];
        if let Some(path) = model_path.filter(|p| !p.is_empty()) {
            args.push(path.to_string());
        }
        args.extend(["--audio-socket".into(), audio_socket.to_string()]);
        // The shell plays its own earcons: it knows which output device the
        // user is listening on, and the core must not open devices (AD-16).
        args.push("--no-sound".into());
        args.extend(["--trigger".into(), self.trigger.flag().into()]);
        args.extend(["--vad".into(), "silero".into()]);
        args.extend(["--language".into(), self.language.clone()]);
        args.extend(["--silence-frames".into(), self.silence_frames.to_string()]);
        args.extend(["--pre-roll-frames".into(), self.pre_roll_frames.to_string()]);
        args.extend(["--max-seconds".into(), trimmed(self.max_seconds)]);
        args.extend(["--min-confidence".into(), "0".into()]);
        args.extend(["--stt".into(), "local".into()]);
        if let Some(commands) = commands.filter(|_| self.commands_enabled) {
            args.extend(["--commands".into(), commands.file.clone()]);
            if let Some((path, name)) = &commands.word {
                args.extend(["--wake-word".into(), path.clone()]);
                args.extend(["--command-word".into(), name.clone()]);
            }
            let url = self.command_llm_url.trim();
            let model = self.command_llm_model.trim();
            if !url.is_empty() && !model.is_empty() {
                args.extend(["--command-llm".into(), url.to_string()]);
                args.extend(["--command-llm-model".into(), model.to_string()]);
            }
        }
        args
    }

    /// `$RANEEN_MACHINE` for scripts: the setting, else the hostname.
    pub fn machine(&self) -> String {
        let name = self.machine_name.trim();
        if name.is_empty() {
            gtk::glib::host_name().to_string()
        } else {
            name.to_string()
        }
    }
}

/// `30.0` → `"30"`, `2.5` → `"2.5"` — the Mac's formatting, so the two shells'
/// logged argv can be diffed.
fn trimmed(value: f64) -> String {
    if value == value.round() && value.abs() < 1e9 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_matches_the_mac_shape_for_the_default_settings() {
        let settings = Settings::default();
        let argv = settings.argv(Some("/m/ggml-base.en-q5_1.bin"), "/run/raneen.sock", None);
        assert_eq!(
            argv,
            [
                "serve",
                "/m/ggml-base.en-q5_1.bin",
                "--audio-socket",
                "/run/raneen.sock",
                "--no-sound",
                "--trigger",
                "hold",
                "--vad",
                "silero",
                "--language",
                "en",
                "--silence-frames",
                "8",
                "--pre-roll-frames",
                "3",
                "--max-seconds",
                "30",
                "--min-confidence",
                "0",
                "--stt",
                "local",
            ]
        );
    }

    #[test]
    fn a_missing_model_leaves_the_core_to_its_own_search() {
        let argv = Settings::default().argv(None, "/s", None);
        assert_eq!(argv[1], "--audio-socket");
    }

    fn command_args() -> CommandArgs {
        CommandArgs {
            file: "/c/commands.json".into(),
            word: Some(("/w/hey_jarvis_v0.1.onnx".into(), "hey_jarvis".into())),
        }
    }

    /// Off means off: a commands file on disk adds nothing to the argv.
    #[test]
    fn commands_reach_the_argv_only_when_enabled() {
        let off = Settings::default();
        let argv = off.argv(None, "/s", Some(&command_args()));
        assert!(!argv.contains(&"--commands".to_string()));

        let on = Settings {
            commands_enabled: true,
            ..Default::default()
        };
        let argv = on.argv(None, "/s", Some(&command_args())).join(" ");
        assert!(
            argv.ends_with(
                "--commands /c/commands.json --wake-word /w/hey_jarvis_v0.1.onnx \
             --command-word hey_jarvis"
            ),
            "{argv}"
        );
    }

    /// A fallback URL without a model is half a setting; the core would
    /// refuse to start, so the shell leaves both out.
    #[test]
    fn the_fallback_needs_both_halves() {
        let half = Settings {
            commands_enabled: true,
            command_llm_url: "http://localhost:11434/v1".into(),
            ..Default::default()
        };
        assert!(!half
            .argv(None, "/s", Some(&command_args()))
            .contains(&"--command-llm".to_string()));
        let whole = Settings {
            command_llm_model: "qwen2.5:7b".into(),
            ..half
        };
        assert!(whole
            .argv(None, "/s", Some(&command_args()))
            .contains(&"--command-llm".to_string()));
    }

    #[test]
    fn switching_trigger_resets_the_values_that_depend_on_it() {
        let mut settings = Settings {
            pre_roll_frames: 1,
            ..Default::default()
        };
        settings.set_trigger(Trigger::Vad);
        assert_eq!(settings.pre_roll_frames, 10);
        assert_eq!(settings.silence_frames, 8);
    }

    #[test]
    fn an_older_settings_file_keeps_what_it_has() {
        let settings: Settings = serde_json::from_str(r#"{"trigger":"toggle"}"#).unwrap();
        assert_eq!(settings.trigger, Trigger::Toggle);
        assert_eq!(settings.model, crate::catalog::DEFAULT_MODEL);
    }

    #[test]
    fn fractional_seconds_are_not_rounded_away() {
        assert_eq!(trimmed(2.5), "2.5");
        assert_eq!(trimmed(30.0), "30");
    }
}
