//! The helper protocol, as this shell reads and writes it.
//!
//! The authority is `protocol/README.md`, not this file. Only the parts the
//! Linux shell acts on are parsed; everything else is kept as `Other` and
//! ignored, because the contract says a newer helper's additive events must
//! not break an older shell.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Ready {
        engine: String,
        model: String,
    },
    /// `armed` | `listen` | `think` | `disarmed` | `off` | `error`.
    State(String),
    Partial(String),
    Transcript(String),
    /// Four RMS values per 80 ms frame.
    Level(Vec<i32>),
    Error(String),
    Pong {
        armed: bool,
    },
    Bye,
    /// Any event this shell does not act on (`speaker_identified`,
    /// `hotword_detected`, `direction`, …).
    Other(String),
}

impl Event {
    /// Parse one stdout line. `None` for a line that is not a JSON object with
    /// an `event` key — which in `serve` is a protocol violation, logged by the
    /// caller rather than silently dropped.
    pub fn parse(line: &str) -> Option<Event> {
        let value: Value = serde_json::from_str(line).ok()?;
        let kind = value.get("event")?.as_str()?;
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Some(match kind {
            "ready" => Event::Ready {
                engine: text("engine"),
                model: text("model"),
            },
            "state" => Event::State(text("pattern")),
            "partial" => Event::Partial(text("text")),
            "transcript" => Event::Transcript(text("text")),
            "level" => Event::Level(
                value
                    .get("rms")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_i64)
                            .map(|v| v as i32)
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            "error" => Event::Error(text("message")),
            "pong" => Event::Pong {
                armed: value.get("armed").and_then(Value::as_bool).unwrap_or(false),
            },
            "bye" => Event::Bye,
            other => Event::Other(other.to_string()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Arm,
    Disarm,
    Quit,
}

impl Command {
    pub fn line(self) -> &'static str {
        match self {
            Command::Arm => "{\"cmd\":\"arm\"}\n",
            Command::Disarm => "{\"cmd\":\"disarm\"}\n",
            Command::Quit => "{\"cmd\":\"quit\"}\n",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_events_the_shell_acts_on() {
        assert_eq!(
            Event::parse(r#"{"event":"transcript","text":"hello"}"#),
            Some(Event::Transcript("hello".into()))
        );
        assert_eq!(
            Event::parse(r#"{"event":"state","pattern":"think"}"#),
            Some(Event::State("think".into()))
        );
        assert_eq!(
            Event::parse(r#"{"event":"level","peak":900,"rms":[1,2,3,4]}"#),
            Some(Event::Level(vec![1, 2, 3, 4]))
        );
        assert_eq!(
            Event::parse(
                r#"{"event":"ready","engine":"whisper-rs","model":"base.en","sample_rate":16000}"#
            ),
            Some(Event::Ready {
                engine: "whisper-rs".into(),
                model: "base.en".into()
            })
        );
    }

    #[test]
    fn an_unknown_event_is_kept_not_fatal() {
        assert_eq!(
            Event::parse(r#"{"event":"direction","azimuth":90}"#),
            Some(Event::Other("direction".into()))
        );
    }

    #[test]
    fn the_zeromq_key_is_not_the_stdout_key() {
        // stdout uses `event`, ZeroMQ uses `type` (CLAUDE.md). A line keyed
        // the ZeroMQ way is not an event on this wire.
        assert_eq!(Event::parse(r#"{"type":"transcript","text":"x"}"#), None);
        assert_eq!(Event::parse("loading model…"), None);
    }

    #[test]
    fn commands_are_one_json_line_each() {
        for cmd in [Command::Arm, Command::Disarm, Command::Quit] {
            let line = cmd.line();
            assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
            let value: Value = serde_json::from_str(line.trim()).unwrap();
            assert!(value.get("cmd").is_some());
        }
    }
}
