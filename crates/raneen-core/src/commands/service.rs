//! The registry plus everything around it that is not matching: the learned
//! phrases on disk, the LLM fallback, and the memory of what it refused.
//!
//! Shared by `serve` (the command thread and the stdin loop) and the
//! `commands` CLI, behind one lock. Matching itself takes microseconds, so
//! the lock is never held across the network: an LLM call releases it and
//! takes it again to learn.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

use super::llm::{Llm, LlmConfig};
use super::{Outcome, Reason, Registry, Via};

pub struct CommandService {
    registry: Mutex<Registry>,
    /// Why the commands file did not load, for the host to show. The
    /// service still exists — dictation must not die of a typo in the
    /// commands file — but matches nothing.
    load_error: Option<String>,
    learned_path: Option<PathBuf>,
    llm: Option<Llm>,
    /// Shapes the LLM said were not commands. Asked once per shape per
    /// run: the same "what time is it" every morning is not worth a GPU.
    refused: Mutex<HashSet<String>>,
    /// The wake word that opens command turns, for the listing.
    word: Option<String>,
}

impl CommandService {
    /// Never fails. A missing or broken file becomes `load_error`.
    pub fn load(
        path: &Path,
        learned_path: Option<PathBuf>,
        llm: Option<LlmConfig>,
        word: Option<String>,
    ) -> Self {
        let (mut registry, load_error) = match std::fs::read_to_string(path) {
            Ok(source) => match Registry::parse(&source) {
                Ok(r) => (r, None),
                Err(errors) => (empty(), Some(errors.join("\n"))),
            },
            Err(e) => (empty(), Some(format!("{}: {e}", path.display()))),
        };
        if let Some(error) = &load_error {
            eprintln!("commands: {} did not load:\n{error}", path.display());
        }
        if let Some(word) = &word {
            // "hey_jarvis" → hey, jarvis: the pre-roll carries the wake word
            // into the turn it opens, and Whisper writes it down.
            let words: Vec<String> = super::text::tokens(&word.replace('_', " "), false);
            registry.add_filler(&words);
        }
        if load_error.is_none() {
            if let Some(learned) = learned_path.as_deref() {
                if let Ok(source) = std::fs::read_to_string(learned) {
                    for warning in registry.load_learned(&source) {
                        eprintln!("commands: {warning}");
                    }
                }
            }
        }
        Self {
            registry: Mutex::new(registry),
            load_error,
            learned_path,
            llm: llm.map(Llm::new),
            refused: Mutex::new(HashSet::new()),
            word,
        }
    }

    pub fn word(&self) -> Option<&str> {
        self.word.as_deref()
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub fn summary(&self) -> String {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let learned: usize = registry.commands().iter().map(|c| c.learned.len()).sum();
        format!(
            "{} commands, {learned} learned phrases{}{}",
            registry.commands().len(),
            match &self.word {
                Some(w) => format!(", opened by \"{w}\""),
                None => String::new(),
            },
            match &self.llm {
                Some(llm) => format!(", fallback {}", llm.label()),
                None => String::new(),
            }
        )
    }

    /// Shapes first; the LLM only for a sentence no shape fits.
    pub fn resolve(&self, text: &str) -> Outcome {
        let (outcome, description, names) = {
            let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            (
                registry.match_text(text),
                registry.describe(),
                registry.names(),
            )
        };
        let Outcome::Unmatched {
            shape,
            reason: Reason::NoMatch,
        } = &outcome
        else {
            // Matched, or refused for a reason no model should overrule —
            // an ambiguity or a value that was not heard is not fixed by
            // asking someone to guess.
            return outcome;
        };
        let Some(llm) = &self.llm else {
            return outcome;
        };
        if self
            .refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(shape)
        {
            return outcome;
        }

        match llm.classify(&description, &names, text) {
            Ok(Some(command)) => {
                let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                match registry.bind_to(&command, text) {
                    Ok((learn_shape, mut m)) => {
                        match registry.learn(&command, &learn_shape) {
                            Ok(true) => {
                                eprintln!("commands: learned {:?} for {command}", m.shape);
                                self.save(&registry);
                            }
                            Ok(false) => {}
                            Err(e) => eprintln!("commands: not learned: {e}"),
                        }
                        m.via = Via::Llm;
                        Outcome::Matched(m)
                    }
                    // The model named a command, but the sentence does not
                    // carry what it needs. Refuse rather than fill a gap.
                    Err(why) => {
                        eprintln!("commands: the fallback chose {command}, but {why}");
                        Outcome::Unmatched {
                            shape: shape.clone(),
                            reason: Reason::NoMatch,
                        }
                    }
                }
            }
            Ok(None) => {
                self.refused
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(shape.clone());
                outcome
            }
            Err(e) => {
                // A fallback that is down costs the fallback, not the
                // command system: shapes keep working.
                eprintln!("commands: fallback failed: {e}");
                outcome
            }
        }
    }

    /// The Try screen's "this means …": learn a sentence for a command.
    pub fn teach(&self, command: &str, text: &str) -> Result<String, String> {
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let (shape, m) = registry.bind_to(command, text)?;
        registry.learn(command, &shape)?;
        self.save(&registry);
        self.refused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&shape);
        Ok(m.shape)
    }

    pub fn unlearn(&self, command: &str, shape: &str) -> Result<(), String> {
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        registry.unlearn(command, shape)?;
        self.save(&registry);
        Ok(())
    }

    /// The `commands` event's body.
    pub fn listing(&self) -> Value {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "commands": registry.listing(),
            "error": self.load_error,
            "word": self.word,
            "fallback": self.llm.as_ref().map(Llm::label),
        })
    }

    fn save(&self, registry: &Registry) {
        let Some(path) = &self.learned_path else {
            return;
        };
        // Write-then-rename, so a crash mid-write cannot leave a half file
        // that loses every phrase learned so far.
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let temporary = path.with_extension("json.tmp");
            let body = serde_json::to_string_pretty(&registry.learned_json())
                .unwrap_or_else(|_| "{}".into());
            std::fs::write(&temporary, body + "\n")?;
            std::fs::rename(&temporary, path)
        })();
        if let Err(e) = result {
            eprintln!("commands: could not save {}: {e}", path.display());
        }
    }
}

/// Where learned phrases go when nobody says: beside the commands file,
/// `commands.json` → `commands.learned.json`.
pub fn default_learned_path(commands: &Path) -> PathBuf {
    let stem = commands
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "commands".into());
    commands.with_file_name(format!("{stem}.learned.json"))
}

fn empty() -> Registry {
    Registry::parse(r#"{"commands": []}"#).expect("an empty registry is valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("raneen-commands-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn taught_phrases_persist_across_a_restart() {
        let dir = scratch("persist");
        let file = dir.join("commands.json");
        std::fs::write(&file, super::super::tests::DESK).unwrap();
        let learned = default_learned_path(&file);
        assert_eq!(learned, dir.join("commands.learned.json"));

        let service = CommandService::load(&file, Some(learned.clone()), None, None);
        assert_eq!(
            service.teach("media_next", "skip this song").unwrap(),
            "skip this song"
        );

        let again = CommandService::load(&file, Some(learned), None, None);
        assert!(matches!(
            again.resolve("skip this song"),
            Outcome::Matched(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dictation must survive a broken commands file.
    #[test]
    fn a_broken_file_is_reported_not_fatal() {
        let dir = scratch("broken");
        let file = dir.join("commands.json");
        std::fs::write(&file, r#"{"commands": [{"name": "x"}]}"#).unwrap();
        let service = CommandService::load(&file, None, None, None);
        assert!(service.load_error().unwrap().contains("phrases"));
        assert!(matches!(
            service.resolve("anything"),
            Outcome::Unmatched { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_wake_word_is_filler_in_its_own_turns() {
        let dir = scratch("word");
        let file = dir.join("commands.json");
        std::fs::write(&file, super::super::tests::DESK).unwrap();
        let service = CommandService::load(&file, None, None, Some("hey_jarvis".into()));
        match service.resolve("Hey Jarvis, switch to linux.") {
            Outcome::Matched(m) => assert_eq!(m.via, Via::Phrase),
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
