//! Voice commands, the shell's half (AD-26): where the commands file lives,
//! the wake words that open a command turn, and running a command's script.
//!
//! The core decides *which* command was said and with which slots; this
//! module decides what happens. That split is basar's gesture rule, and it is
//! why the core never sees `run`: a command's script is the shell's field,
//! kept in the same file only so that one file describes a command.

use crate::download::Target;
use serde_json::Value;
use std::path::PathBuf;

/// `$XDG_CONFIG_HOME/raneen/commands.json`, beside settings.json.
pub fn file() -> PathBuf {
    gtk::glib::user_config_dir()
        .join("raneen")
        .join("commands.json")
}

/// What a new user starts from: the desk example — a KVM switch, volume,
/// screen lock. Written once, never overwritten: after that it is theirs.
const STARTER: &str = include_str!("../../../examples/commands/desk.json");

/// Make sure there is a commands file to load and edit.
pub fn ensure_file() -> std::io::Result<PathBuf> {
    let path = file();
    if !path.exists() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, STARTER)?;
    }
    Ok(path)
}

// ---------------------------------------------------------------------------
// Wake words
// ---------------------------------------------------------------------------

/// The openWakeWord release `tools/fetch-wakeword-models.sh` uses. Pinned by
/// hash like the whisper catalogue (AD-21): a truncated download or a captive
/// portal page must never reach the core as a model.
const RELEASE: &str = "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/";

pub struct WakeWord {
    pub name: &'static str,
    pub title: &'static str,
    bytes: u64,
    sha256: &'static str,
}

/// The two feature models every classifier shares.
const FEATURES: [(&str, u64, &str); 2] = [
    (
        "melspectrogram.onnx",
        1_087_958,
        "ba2b0e0f8b7b875369a2c89cb13360ff53bac436f2895cced9f479fa65eb176f",
    ),
    (
        "embedding_model.onnx",
        1_326_578,
        "70d164290c1d095d1d4ee149bc5e00543250a7316b59f31d056cff7bd3075c1f",
    ),
];

/// Hey Jarvis first: "Alexa" would wake every Echo in the room too.
pub const WAKE_WORDS: &[WakeWord] = &[
    WakeWord {
        name: "hey_jarvis",
        title: "Hey Jarvis",
        bytes: 1_271_370,
        sha256: "94a13cfe60075b132f6a472e7e462e8123ee70861bc3fb58434a73712ee0d2cb",
    },
    WakeWord {
        name: "hey_mycroft",
        title: "Hey Mycroft",
        bytes: 857_691,
        sha256: "c2a311e8fa1338de89c31b3b46dc4dffd4af2f9a8d6ddead48893c2d301b1f18",
    },
    WakeWord {
        name: "alexa",
        title: "Alexa",
        bytes: 854_246,
        sha256: "6ff566a01d12670e8d9e3c59da32651db1575d17272a601b7f8a39283dfbae3e",
    },
];

/// Where the core looks for them (`RANEEN_WAKEWORD_DIR`, else the cache).
pub fn wake_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RANEEN_WAKEWORD_DIR") {
        return PathBuf::from(dir);
    }
    gtk::glib::home_dir().join(".cache/raneen/wakeword")
}

pub fn find_word(name: &str) -> Option<&'static WakeWord> {
    WAKE_WORDS.iter().find(|w| w.name == name)
}

impl WakeWord {
    pub fn classifier(&self) -> PathBuf {
        wake_dir().join(format!("{}_v0.1.onnx", self.name))
    }

    /// Everything this word needs, feature models first.
    pub fn targets(&self) -> Vec<Target> {
        let mut targets: Vec<Target> = FEATURES
            .iter()
            .map(|(file, bytes, sha256)| Target {
                url: format!("{RELEASE}{file}"),
                dest: wake_dir().join(file),
                bytes: *bytes,
                sha256,
            })
            .collect();
        targets.push(Target {
            url: format!("{RELEASE}{}_v0.1.onnx", self.name),
            dest: self.classifier(),
            bytes: self.bytes,
            sha256: self.sha256,
        });
        targets
    }

    pub fn is_installed(&self) -> bool {
        self.targets().iter().all(Target::is_present)
    }

    /// The key a download of this word is tracked under, beside model names.
    pub fn download_key(&self) -> String {
        format!("wakeword:{}", self.name)
    }
}

// ---------------------------------------------------------------------------
// Running a command
// ---------------------------------------------------------------------------

/// A command's `run` line from the commands file, if it has one.
///
/// Read at the moment of the command rather than cached: the file is meant to
/// be edited by hand, and a script that changed should run as it is now. It
/// is a few kilobytes.
pub fn script_for(name: &str) -> Option<String> {
    let text = std::fs::read_to_string(file()).ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    root.get("commands")?
        .as_array()?
        .iter()
        .find(|c| c.get("name").and_then(Value::as_str) == Some(name))?
        .get("run")?
        .as_str()
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
}

/// The environment a script runs with. **Values travel only here**, never
/// spliced into the command line: a slot value comes from speech, and a
/// sentence must not be able to become shell syntax.
pub fn environment(name: &str, slots: &Value, text: &str, machine: &str) -> Vec<(String, String)> {
    let mut env = vec![
        ("RANEEN_COMMAND".to_string(), name.to_string()),
        ("RANEEN_TEXT".to_string(), text.to_string()),
        ("RANEEN_MACHINE".to_string(), machine.to_string()),
        ("RANEEN_SLOTS".to_string(), slots.to_string()),
    ];
    if let Some(map) = slots.as_object() {
        for (slot, value) in map {
            let key: String = slot
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            let joined = match value {
                Value::String(s) => s.clone(),
                Value::Array(items) => items
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .collect::<Vec<_>>()
                    .join(","),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            env.push((format!("RANEEN_{key}"), joined));
        }
    }
    env
}

/// Run `script` with `sh -c` on a worker thread; `done` gets the outcome,
/// from that thread. Bounded at 30 s — a script that hangs must not leave a
/// process behind for every command spoken.
pub fn run(
    script: String,
    env: Vec<(String, String)>,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    std::thread::spawn(move || {
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .envs(env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return done(Err(format!("could not start: {e}"))),
        };
        for _ in 0..300 {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return done(Ok(())),
                Ok(Some(status)) => {
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
                    }
                    let last = stderr.lines().last().unwrap_or("").to_string();
                    return done(Err(format!(
                        "{status}{}",
                        if last.is_empty() {
                            String::new()
                        } else {
                            format!(": {last}")
                        }
                    )));
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
                Err(e) => return done(Err(e.to_string())),
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        done(Err("still running after 30 s, stopped".into()));
    });
}

/// "devices keyboard, mouse · target linux" — slots for a toast or a row.
pub fn describe_slots(slots: &Value) -> String {
    let Some(map) = slots.as_object() else {
        return String::new();
    };
    map.iter()
        .map(|(k, v)| {
            let value = match v {
                Value::String(s) => s.clone(),
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                other => other.to_string(),
            };
            format!("{k} {value}")
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slots_become_upper_case_variables_and_lists_join() {
        let env = environment(
            "kvm_switch",
            &json!({"devices": ["keyboard", "mouse"], "target": "linux", "level": 30}),
            "switch the keyboard and mouse to linux",
            "tower",
        );
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("RANEEN_COMMAND"), Some("kvm_switch"));
        assert_eq!(get("RANEEN_DEVICES"), Some("keyboard,mouse"));
        assert_eq!(get("RANEEN_TARGET"), Some("linux"));
        assert_eq!(get("RANEEN_LEVEL"), Some("30"));
        assert_eq!(get("RANEEN_MACHINE"), Some("tower"));
    }

    /// Speech reaches the script as data. A sentence containing shell syntax
    /// must arrive verbatim in a variable and run nothing.
    #[test]
    fn a_spoken_value_is_never_shell_syntax() {
        let (tx, rx) = std::sync::mpsc::channel();
        let marker = std::env::temp_dir().join(format!("raneen-injected-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let env = environment(
            "x",
            &json!({}),
            &format!("$(touch {})", marker.display()),
            "m",
        );
        run("test -n \"$RANEEN_TEXT\"".into(), env, move |r| {
            let _ = tx.send(r);
        });
        assert_eq!(rx.recv().unwrap(), Ok(()));
        assert!(!marker.exists(), "the spoken text was executed");
    }

    #[test]
    fn a_failing_script_reports_its_last_error_line() {
        let (tx, rx) = std::sync::mpsc::channel();
        run("echo nope >&2; exit 3".into(), vec![], move |r| {
            let _ = tx.send(r);
        });
        let err = rx.recv().unwrap().unwrap_err();
        assert!(err.contains('3') && err.contains("nope"), "{err}");
    }

    #[test]
    fn the_starter_file_is_a_valid_commands_file() {
        let value: Value = serde_json::from_str(STARTER).unwrap();
        assert!(value["commands"].as_array().is_some_and(|c| !c.is_empty()));
    }

    #[test]
    fn every_wake_word_ships_its_feature_models_first() {
        for word in WAKE_WORDS {
            let targets = word.targets();
            assert_eq!(targets.len(), 3);
            assert!(targets[2]
                .dest
                .ends_with(format!("{}_v0.1.onnx", word.name)));
        }
    }
}
