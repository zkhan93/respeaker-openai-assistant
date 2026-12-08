//! The optional fallback: an OpenAI-compatible chat endpoint picks the
//! command when no shape fits.
//!
//! ## What it is allowed to decide
//!
//! **Only which command, never a slot value.** The schema it answers in has
//! one field, an enum of command names plus `"none"`. Slot values still come
//! from alias lookup over what was heard, so the model cannot invent the
//! machine to switch to — the failure both models in the feasibility test
//! showed ("switch the keyboard to windows" → linux).
//!
//! ## Why it is optional and remote-shaped
//!
//! Models small enough to run anywhere misread intent; models that read it
//! well want a GPU (AD-26 has the numbers). So this is a URL, not a bundled
//! model: Ollama or llama-server on the desktop, a GPU box on the LAN, or a
//! cloud API. Any answer that binds is learned as a shape, so a sentence
//! reaches the model once and is free after that — the cost falls to zero
//! with use, which is what makes a slow model acceptable at all.
//!
//! `ureq`, blocking, no async runtime — the same rule as the rest of the
//! core. It is called from the command thread, never the audio path.

use std::time::Duration;

use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct LlmConfig {
    /// Up to and including `/v1`: `http://localhost:11434/v1`.
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
}

pub struct Llm {
    agent: ureq::Agent,
    endpoint: String,
    config: LlmConfig,
}

impl Llm {
    pub fn new(config: LlmConfig) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(config.timeout))
            // Read a non-2xx body: "model not found" is in it.
            .http_status_as_error(false)
            .build()
            .into();
        let endpoint = format!("{}/chat/completions", config.base_url.trim_end_matches('/'));
        Self {
            agent,
            endpoint,
            config,
        }
    }

    pub fn label(&self) -> String {
        format!("{} at {}", self.config.model, self.config.base_url)
    }

    /// `Ok(Some(name))`, `Ok(None)` for "not a command", or why it failed.
    pub fn classify(
        &self,
        registry_description: &str,
        names: &[String],
        text: &str,
    ) -> Result<Option<String>, String> {
        let mut choices: Vec<Value> = names.iter().map(|n| json!(n)).collect();
        choices.push(json!("none"));
        let body = json!({
            "model": self.config.model,
            "temperature": 0,
            "messages": [
                {"role": "system", "content": system_prompt(registry_description)},
                {"role": "user", "content": text},
            ],
            // Structured output: the model can only answer with a name on
            // the list. Plain "reply with JSON" lets a small model reply
            // with an essay, or a command that does not exist.
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "command",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "properties": {"command": {"type": "string", "enum": choices}},
                        "required": ["command"],
                        "additionalProperties": false,
                    },
                },
            },
        });

        let mut request = self
            .agent
            .post(&self.endpoint)
            .header("Content-Type", "application/json");
        if let Some(key) = self.config.api_key.as_deref().filter(|k| !k.is_empty()) {
            request = request.header("Authorization", &format!("Bearer {key}"));
        }
        let mut response = request
            .send(body.to_string().as_bytes())
            .map_err(|e| format!("{} did not answer: {e}", self.endpoint))?;
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("could not read {}: {e}", self.endpoint))?;
        if !(200..300).contains(&status) {
            let detail: String = text.chars().take(300).collect();
            return Err(format!("{} answered {status}: {detail}", self.endpoint));
        }
        parse_choice(&text, names)
    }
}

/// The examples are generic on purpose and they are load-bearing: without
/// them qwen2.5 7B answered "should I switch to a mac" with the switch
/// command, and that answer was learned. An instruction alone ("a question
/// is none") did not stop it; showing the contrast did.
fn system_prompt(registry: &str) -> String {
    format!(
        "You decide whether one spoken sentence is an instruction to a desktop voice assistant \
         to run one of these commands right now. The sentence comes from speech recognition, so \
         it may be lowercase, unpunctuated, or have misheard words.\n\n\
         Commands:\n{registry}\n\
         Answer \"none\" unless the sentence tells the assistant to do one of these now.\n\
         These are \"none\" even when they mention the same things:\n\
         - a question about whether to do it: \"should I switch to the other one\", \"can I lock it\"\n\
         - a statement or a story: \"I switched last year\", \"the screen is broken\"\n\
         - a wish or opinion: \"I love this keyboard\", \"maybe later\"\n\
         - a request for something not listed: another computer, app, device or action\n\
         These are commands: \"switch it over to the other one\", \"go ahead and lock it\", \
         \"put it on the other machine please\"."
    )
}

/// The command name out of a chat completion.
fn parse_choice(body: &str, names: &[String]) -> Result<Option<String>, String> {
    let response: Value =
        serde_json::from_str(body).map_err(|e| format!("not a chat completion: {e}"))?;
    let content = response["choices"][0]["message"]["content"]
        .as_str()
        .ok_or("the completion has no message content")?;
    // The first JSON value, not the whole string: some servers append a
    // stray character after it when the grammar is not enforced (seen with
    // qwen3.5 under Ollama), and the object itself is still fine.
    let start = content.find('{').ok_or("the answer is not JSON")?;
    let answer: Value = serde_json::Deserializer::from_str(&content[start..])
        .into_iter::<Value>()
        .next()
        .ok_or("the answer is not JSON")?
        .map_err(|e| format!("the answer is not JSON: {e}"))?;
    match answer["command"].as_str() {
        Some("none") => Ok(None),
        Some(name) if names.iter().any(|n| n == name) => Ok(Some(name.to_string())),
        Some(name) => Err(format!("answered {name:?}, which is not a command")),
        None => Err("the answer has no \"command\"".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completion(content: &str) -> String {
        json!({"choices": [{"message": {"content": content}}]}).to_string()
    }

    fn names() -> Vec<String> {
        vec!["kvm_switch".into(), "mute".into()]
    }

    #[test]
    fn a_name_on_the_list_is_the_answer() {
        assert_eq!(
            parse_choice(&completion(r#"{"command":"mute"}"#), &names()),
            Ok(Some("mute".into()))
        );
    }

    #[test]
    fn none_is_not_a_command() {
        assert_eq!(
            parse_choice(&completion(r#"{"command":"none"}"#), &names()),
            Ok(None)
        );
    }

    /// Without grammar enforcement a model can answer anything; an unknown
    /// name is an error, never a command.
    #[test]
    fn a_name_off_the_list_is_refused() {
        assert!(parse_choice(&completion(r#"{"command":"reboot"}"#), &names()).is_err());
    }

    #[test]
    fn trailing_junk_after_the_object_is_tolerated() {
        assert_eq!(
            parse_choice(&completion("{\"command\": \"kvm_switch\"},"), &names()),
            Ok(Some("kvm_switch".into()))
        );
    }
}
