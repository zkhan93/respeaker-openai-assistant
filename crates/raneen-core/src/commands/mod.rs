//! Voice commands: a sentence in, a named command with its slots out.
//!
//! ```text
//!   "switch the keyboard and mouse to Linux"
//!        │ normalise, drop filler          (text.rs)
//!        ▼
//!   switch keyboard and mouse to linux
//!        │ slot words → placeholders, by alias lookup
//!        ▼
//!   switch {devices} to {target}           devices = [keyboard, mouse], target = linux
//!        │ exact shape? one inserted word? (this file)    else → LLM, then learned (service.rs)
//!        ▼
//!   {"command": "kvm_switch", "slots": {"devices": [...], "target": "linux"}}
//! ```
//!
//! ## Why shapes, and not a model
//!
//! Measured before this was written (2026-12-08, 50 sentences, see AD-26):
//! small LLMs that run on a laptop CPU either misread intent or cannot tell
//! "switch to the mac" from "should I switch to a mac"; sentence embeddings
//! cannot either — they measure topic, not request. What *is* reliable is
//! that slot values are a closed list. Finding them by lookup and replacing
//! them with placeholders turns every combination of devices and machines
//! into one **shape**, so one phrase the user taught covers all of them,
//! with zero wrong answers on the test set.
//!
//! ## What may never happen
//!
//! * **A slot value that was not heard.** Values come only from alias
//!   lookup. "switch the keyboard to windows" has no target anybody
//!   registered, so it matches nothing — it does not become "linux" because
//!   that was the nearest thing on the list, which is what both LLMs did.
//! * **Two commands for one sentence.** Shapes are unique across the file,
//!   checked at load. A sentence that fuzzily fits two is refused, the way
//!   an ambiguous voiceprint creates nobody.
//! * **A negation absorbed.** The one-extra-word tolerance never accepts
//!   "not", "don't", "never"…, so "never mute" is not "mute".

pub mod llm;
pub mod service;
pub mod text;

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use text::{is_placeholder, number_at, placeholder_name, tokens, FILLER, NEGATION};

/// The placeholder every number becomes, whatever its slot is called.
///
/// Numbers are found by pattern, not by alias, so the matcher cannot know
/// which command's slot one belongs to until the shape has picked the
/// command. Each command has at most one number slot, which is what makes
/// this unambiguous.
const NUMBER: &str = "{#}";

#[derive(Debug, Clone, PartialEq)]
pub enum SlotKind {
    /// One of a closed list of values, each with the words that name it.
    Choice {
        values: Vec<String>,
        /// "keyboard and mouse and right desktop" — several values joined.
        many: bool,
        /// Used when the sentence names none. `None` makes the slot
        /// required: a sentence that does not say it matches nothing.
        default: Option<Vec<String>>,
    },
    Number {
        default: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub name: String,
    pub kind: SlotKind,
}

impl Slot {
    fn required(&self) -> bool {
        match &self.kind {
            SlotKind::Choice { default, .. } => default.is_none(),
            SlotKind::Number { default } => default.is_none(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Command {
    pub name: String,
    /// Optional, for the LLM fallback: "Move keyboard, mouse and monitors
    /// to another computer" helps it more than the phrases alone.
    pub description: Option<String>,
    pub slots: Vec<Slot>,
    /// The phrases from the file, as shapes — what the matcher compares.
    pub phrases: Vec<String>,
    /// Shapes added later: taught on the Try screen, or answered by the LLM.
    pub learned: Vec<String>,
}

impl Command {
    fn number_slot(&self) -> Option<&Slot> {
        self.slots
            .iter()
            .find(|s| matches!(s.kind, SlotKind::Number { .. }))
    }

    fn slot(&self, name: &str) -> Option<&Slot> {
        self.slots.iter().find(|s| s.name == name)
    }

    /// Index form (`{#}`) → the form shown to people (`{level}`).
    fn render(&self, shape: &str) -> String {
        match self.number_slot() {
            Some(slot) => shape.replace(NUMBER, &format!("{{{}}}", slot.name)),
            None => shape.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum AliasTarget {
    Value(String),
    /// "everything", "both monitors": one phrase, several values.
    Group(Vec<String>),
}

#[derive(Debug, Clone)]
struct Alias {
    words: Vec<String>,
    slot: String,
    target: AliasTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// A phrase from the commands file, word for word.
    Phrase,
    /// A shape learned earlier, word for word.
    Learned,
    /// A known shape with one extra, harmless word.
    Fuzzy,
    /// The LLM fallback chose it; the shape is learned from now on.
    Llm,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Via::Phrase => "phrase",
            Via::Learned => "learned",
            Via::Fuzzy => "fuzzy",
            Via::Llm => "llm",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reason {
    /// Nothing was said, or nothing but filler.
    Empty,
    NoMatch,
    /// Two commands fit equally well. Refused, never guessed.
    Ambiguous(Vec<String>),
    /// The shape picked a command but a value it needs was never heard.
    MissingSlot {
        command: String,
        slot: String,
    },
    /// A value that names something this command's slot does not offer.
    InvalidSlot {
        command: String,
        slot: String,
    },
}

impl Reason {
    pub fn code(&self) -> &'static str {
        match self {
            Reason::Empty => "no_speech",
            Reason::NoMatch => "no_match",
            Reason::Ambiguous(_) => "ambiguous",
            Reason::MissingSlot { .. } => "missing_slot",
            Reason::InvalidSlot { .. } => "invalid_slot",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Reason::Empty => "nothing was said".into(),
            Reason::NoMatch => "no command has this shape".into(),
            Reason::Ambiguous(names) => format!("fits {} equally", names.join(" and ")),
            Reason::MissingSlot { command, slot } => {
                format!("{command} needs {{{slot}}}, and none of its words was heard")
            }
            Reason::InvalidSlot { command, slot } => {
                format!("{command}'s {{{slot}}} does not offer what was said")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub command: String,
    /// In the command's slot order, as JSON: a string, a list, or a number.
    pub slots: Vec<(String, Value)>,
    pub via: Via,
    /// What the sentence looked like to the matcher, rendered for people.
    pub shape: String,
}

impl Match {
    pub fn slots_json(&self) -> Value {
        Value::Object(self.slots.iter().cloned().collect::<Map<_, _>>())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Matched(Match),
    Unmatched { shape: String, reason: Reason },
}

/// Slot values found in a sentence, by alias and by pattern.
#[derive(Debug, Default)]
struct Found {
    values: HashMap<String, Vec<String>>,
    numbers: Vec<i64>,
}

/// The commands, their words, and every shape that means one of them.
#[derive(Debug, Clone)]
pub struct Registry {
    commands: Vec<Command>,
    /// Longest first, so "right desktop" wins over "desktop".
    aliases: Vec<Alias>,
    /// Slot names that take lists. Global, because the shape is computed
    /// before anything knows which command it is.
    many: HashSet<String>,
    /// Shape (index form) → (command index, learned?).
    shapes: HashMap<String, (usize, bool)>,
    filler: Vec<String>,
}

impl Registry {
    /// Parse a commands file. Every problem is reported, not just the
    /// first: a file being written by hand has several at once, and fixing
    /// them one restart at a time is how a feature gets abandoned.
    pub fn parse(source: &str) -> Result<Self, Vec<String>> {
        let root: Value =
            serde_json::from_str(source).map_err(|e| vec![format!("not JSON: {e}")])?;
        let Some(list) = root.get("commands").and_then(Value::as_array) else {
            return Err(vec!["expected an object with a \"commands\" list".into()]);
        };

        let mut errors = Vec::new();
        let mut commands = Vec::new();
        let mut raw_phrases: Vec<Vec<String>> = Vec::new();
        let mut names = HashSet::new();

        for (index, item) in list.iter().enumerate() {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let label = if name.is_empty() {
                format!("command #{}", index + 1)
            } else {
                name.to_string()
            };
            if !valid_name(name) {
                errors.push(format!(
                    "{label}: \"name\" must be lowercase letters, digits and _ (got {name:?})"
                ));
            } else if !names.insert(name.to_string()) {
                errors.push(format!("{label}: defined twice"));
            }

            let mut slots = Vec::new();
            if let Some(map) = item.get("slots") {
                match map.as_object() {
                    Some(map) => {
                        for (slot_name, spec) in map {
                            match parse_slot(slot_name, spec) {
                                Ok(slot) => slots.push(slot),
                                Err(e) => errors.push(format!("{label}: slot {slot_name}: {e}")),
                            }
                        }
                    }
                    None => errors.push(format!("{label}: \"slots\" must be an object")),
                }
            }
            if slots
                .iter()
                .filter(|s| matches!(s.kind, SlotKind::Number { .. }))
                .count()
                > 1
            {
                errors.push(format!(
                    "{label}: at most one number slot per command — a sentence with two \
                     numbers could not say which is which"
                ));
            }

            let phrases: Vec<String> = item
                .get("phrases")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if phrases.is_empty() {
                errors.push(format!("{label}: needs at least one entry in \"phrases\""));
            }
            raw_phrases.push(phrases);

            commands.push(Command {
                name: name.to_string(),
                description: item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                slots,
                phrases: Vec::new(),
                learned: Vec::new(),
            });
        }

        let mut registry = Registry {
            commands,
            aliases: Vec::new(),
            many: HashSet::new(),
            shapes: HashMap::new(),
            filler: FILLER.iter().map(|w| w.to_string()).collect(),
        };
        registry.build_aliases(list, &mut errors);

        for (index, phrases) in raw_phrases.iter().enumerate() {
            for phrase in phrases {
                match registry.phrase_shape(index, phrase) {
                    Ok(shape) => {
                        if let Err(e) = registry.insert_shape(index, &shape, false) {
                            errors.push(e);
                        } else if !registry.commands[index].phrases.contains(&shape) {
                            registry.commands[index].phrases.push(shape);
                        }
                    }
                    Err(e) => errors.push(format!(
                        "{}: phrase {phrase:?}: {e}",
                        registry.commands[index].name
                    )),
                }
            }
        }

        if errors.is_empty() {
            Ok(registry)
        } else {
            Err(errors)
        }
    }

    /// Words to ignore on top of [`FILLER`] — the wake word's own words,
    /// which the pre-roll carries into every command turn it opens.
    pub fn add_filler(&mut self, words: &[String]) {
        for word in words {
            if !self.filler.contains(word) {
                self.filler.push(word.clone());
            }
        }
    }

    pub fn commands(&self) -> &[Command] {
        &self.commands
    }

    fn command_index(&self, name: &str) -> Option<usize> {
        self.commands.iter().position(|c| c.name == name)
    }

    fn build_aliases(&mut self, list: &[Value], errors: &mut Vec<String>) {
        let mut by_words: HashMap<Vec<String>, (String, AliasTarget, String)> = HashMap::new();
        let mut list_slot: HashMap<String, (bool, String)> = HashMap::new();

        for (command, item) in self.commands.iter().zip(list) {
            for slot in &command.slots {
                let SlotKind::Choice { values, many, .. } = &slot.kind else {
                    continue;
                };
                match list_slot.get(&slot.name) {
                    Some((other, owner)) if other != many => errors.push(format!(
                        "slot {} takes a list in one of {owner} and {} but not the other — \
                         the same name must mean the same thing everywhere",
                        slot.name, command.name
                    )),
                    _ => {
                        list_slot.insert(slot.name.clone(), (*many, command.name.clone()));
                    }
                }
                if *many {
                    self.many.insert(slot.name.clone());
                }

                let spec = &item["slots"][&slot.name];
                let mut entries: Vec<(String, AliasTarget)> = Vec::new();
                for value in values {
                    // The value's own name is always one of its words, so
                    // `"keyboard": []` is enough for the obvious case.
                    entries.push((value.replace('_', " "), AliasTarget::Value(value.clone())));
                    if let Some(words) = spec["values"][value].as_array() {
                        for w in words.iter().filter_map(Value::as_str) {
                            entries.push((w.to_string(), AliasTarget::Value(value.clone())));
                        }
                    }
                }
                if let Some(groups) = spec.get("groups").and_then(Value::as_object) {
                    for (words, members) in groups {
                        let members: Vec<String> = members
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if let Some(bad) = members.iter().find(|m| !values.contains(m)) {
                            errors.push(format!(
                                "{}: slot {}: group {words:?} names {bad:?}, which is not one of its values",
                                command.name, slot.name
                            ));
                        }
                        entries.push((words.clone(), AliasTarget::Group(members)));
                    }
                }

                for (words, target) in entries {
                    let normalised: Vec<String> = tokens(&words, false)
                        .into_iter()
                        .filter(|w| !self.filler.contains(w))
                        .collect();
                    if normalised.is_empty() {
                        errors.push(format!(
                            "{}: slot {}: {words:?} is nothing but filler words",
                            command.name, slot.name
                        ));
                        continue;
                    }
                    if number_at(&normalised, 0).is_some() && normalised.len() == 1 {
                        errors.push(format!(
                            "{}: slot {}: {words:?} is a number, and numbers belong to number slots",
                            command.name, slot.name
                        ));
                        continue;
                    }
                    match by_words.get(&normalised) {
                        Some((other_slot, other_target, owner))
                            if other_slot != &slot.name || other_target != &target =>
                        {
                            errors.push(format!(
                                "{words:?} names two things: {} in {owner} and {} in {} — \
                                 a word may only ever mean one value",
                                describe_target(other_slot, other_target),
                                describe_target(&slot.name, &target),
                                command.name
                            ));
                        }
                        Some(_) => {}
                        None => {
                            by_words.insert(
                                normalised.clone(),
                                (slot.name.clone(), target.clone(), command.name.clone()),
                            );
                            self.aliases.push(Alias {
                                words: normalised,
                                slot: slot.name.clone(),
                                target,
                            });
                        }
                    }
                }
            }
        }
        self.aliases
            .sort_by_key(|a| std::cmp::Reverse(a.words.len()));
    }

    /// Words → shape tokens and the slot values found on the way.
    ///
    /// `phrase_of` is set for a phrase from the file, where `{slot}`
    /// placeholders are allowed and a number slot's becomes [`NUMBER`].
    fn delex(&self, words: Vec<String>, phrase_of: Option<&Command>) -> (Vec<String>, Found) {
        let words: Vec<String> = words
            .into_iter()
            .filter(|w| !self.filler.contains(w))
            .collect();
        let mut out: Vec<String> = Vec::new();
        let mut found = Found::default();
        let mut i = 0;
        while i < words.len() {
            if let Some(command) = phrase_of {
                if is_placeholder(&words[i]) {
                    let name = placeholder_name(&words[i]);
                    let is_number = command.number_slot().is_some_and(|s| s.name == name);
                    push_collapsed(
                        &mut out,
                        if is_number {
                            NUMBER.to_string()
                        } else {
                            words[i].clone()
                        },
                        &self.many,
                    );
                    i += 1;
                    continue;
                }
            }
            if let Some(alias) = self
                .aliases
                .iter()
                .find(|a| words[i..].starts_with(&a.words))
            {
                let entry = found.values.entry(alias.slot.clone()).or_default();
                match &alias.target {
                    AliasTarget::Value(v) => entry.push(v.clone()),
                    AliasTarget::Group(vs) => entry.extend(vs.iter().cloned()),
                }
                push_collapsed(&mut out, format!("{{{}}}", alias.slot), &self.many);
                i += alias.words.len();
                continue;
            }
            if let Some((value, used)) = number_at(&words, i) {
                found.numbers.push(value);
                push_collapsed(&mut out, NUMBER.to_string(), &self.many);
                i += used;
                continue;
            }
            push_collapsed(&mut out, words[i].clone(), &self.many);
            i += 1;
        }
        (out, found)
    }

    fn phrase_shape(&self, index: usize, phrase: &str) -> Result<String, String> {
        let command = &self.commands[index];
        let (shape, _) = self.delex(tokens(phrase, true), Some(command));
        if shape.is_empty() {
            return Err("is nothing but filler words".into());
        }
        self.check_shape(command, &shape)?;
        Ok(shape.join(" "))
    }

    /// The rules a shape must follow to belong to a command, whether it
    /// came from the file, the Try screen or the LLM.
    fn check_shape(&self, command: &Command, shape: &[String]) -> Result<(), String> {
        for token in shape.iter().filter(|t| is_placeholder(t)) {
            if token == NUMBER {
                if command.number_slot().is_none() {
                    return Err(format!(
                        "has a number, and {} has no number slot",
                        command.name
                    ));
                }
                continue;
            }
            let name = placeholder_name(token);
            match command.slot(name) {
                Some(Slot {
                    kind: SlotKind::Choice { .. },
                    ..
                }) => {}
                _ => {
                    return Err(format!(
                        "uses {{{name}}} — either written that way or because one of its \
                         words names a {name} value — and {} has no such slot",
                        command.name
                    ))
                }
            }
            if !self.many.contains(name) && shape.iter().filter(|t| *t == token).count() > 1 {
                return Err(format!("says {{{name}}} twice, and it is not a list"));
            }
        }
        for slot in command.slots.iter().filter(|s| s.required()) {
            let token = match slot.kind {
                SlotKind::Number { .. } => NUMBER.to_string(),
                SlotKind::Choice { .. } => format!("{{{}}}", slot.name),
            };
            if !shape.contains(&token) {
                return Err(format!(
                    "never says {{{}}}, and it has no default, so this phrase could never \
                     produce a complete command",
                    slot.name
                ));
            }
        }
        Ok(())
    }

    fn insert_shape(&mut self, index: usize, shape: &str, learned: bool) -> Result<(), String> {
        match self.shapes.get(shape) {
            Some((other, _)) if *other != index => Err(format!(
                "{:?} would mean both {} and {} — one sentence, one command",
                self.commands[index].render(shape),
                self.commands[*other].name,
                self.commands[index].name
            )),
            Some(_) => Ok(()),
            None => {
                self.shapes.insert(shape.to_string(), (index, learned));
                Ok(())
            }
        }
    }

    /// Match one sentence. No model, no I/O: microseconds.
    pub fn match_text(&self, text: &str) -> Outcome {
        let (shape, found) = self.delex(tokens(text, false), None);
        let joined = shape.join(" ");
        if shape.is_empty() {
            return Outcome::Unmatched {
                shape: joined,
                reason: Reason::Empty,
            };
        }

        if let Some(&(index, learned)) = self.shapes.get(&joined) {
            let via = if learned { Via::Learned } else { Via::Phrase };
            return self.finish(index, &joined, &found, via);
        }

        // One extra word, never a placeholder and never a negation.
        let mut candidates: Vec<usize> = Vec::new();
        for (known, &(index, _)) in &self.shapes {
            if one_insertion(&shape, known) && !candidates.contains(&index) {
                candidates.push(index);
            }
        }
        match candidates.as_slice() {
            [index] => self.finish(*index, &joined, &found, Via::Fuzzy),
            [] => Outcome::Unmatched {
                shape: joined,
                reason: Reason::NoMatch,
            },
            many => {
                let mut names: Vec<String> = many
                    .iter()
                    .map(|i| self.commands[*i].name.clone())
                    .collect();
                names.sort();
                Outcome::Unmatched {
                    shape: joined,
                    reason: Reason::Ambiguous(names),
                }
            }
        }
    }

    fn finish(&self, index: usize, shape: &str, found: &Found, via: Via) -> Outcome {
        let command = &self.commands[index];
        match bind(command, found) {
            Ok(slots) => Outcome::Matched(Match {
                command: command.name.clone(),
                slots,
                via,
                shape: command.render(shape),
            }),
            Err(reason) => Outcome::Unmatched {
                shape: command.render(shape),
                reason,
            },
        }
    }

    /// Bind a sentence to a command someone else chose — the LLM, or the
    /// person on the Try screen — and return the shape that would teach it.
    ///
    /// The shape check is skipped (that is the point: no known shape fit)
    /// but every slot rule is not. A value must still have been *heard*.
    pub fn bind_to(&self, command: &str, text: &str) -> Result<(String, Match), String> {
        let index = self
            .command_index(command)
            .ok_or_else(|| format!("there is no command called {command:?}"))?;
        let cmd = &self.commands[index];
        let (shape, found) = self.delex(tokens(text, false), None);
        if shape.is_empty() {
            return Err("nothing to learn: the sentence is empty".into());
        }
        let shape_str = shape.join(" ");
        self.check_shape(cmd, &shape)
            .map_err(|e| format!("{:?} {e}", cmd.render(&shape_str)))?;
        let slots = bind(cmd, &found).map_err(|r| r.describe())?;
        Ok((
            shape_str.clone(),
            Match {
                command: cmd.name.clone(),
                slots,
                via: Via::Llm,
                shape: cmd.render(&shape_str),
            },
        ))
    }

    /// Add a learned shape (index form). `Ok(false)` if it was known.
    pub fn learn(&mut self, command: &str, shape: &str) -> Result<bool, String> {
        let index = self
            .command_index(command)
            .ok_or_else(|| format!("there is no command called {command:?}"))?;
        if self.shapes.get(shape).is_some_and(|(i, _)| *i == index) {
            return Ok(false);
        }
        self.insert_shape(index, shape, true)?;
        let rendered = self.commands[index].render(shape);
        self.commands[index].learned.push(rendered);
        Ok(true)
    }

    /// Remove a learned shape, given as shown to people (`{level}`).
    pub fn unlearn(&mut self, command: &str, shape: &str) -> Result<(), String> {
        let index = self
            .command_index(command)
            .ok_or_else(|| format!("there is no command called {command:?}"))?;
        let cmd = &mut self.commands[index];
        let Some(position) = cmd.learned.iter().position(|s| s == shape) else {
            return Err(format!("{command} has no learned phrase {shape:?}"));
        };
        cmd.learned.remove(position);
        let index_form = match cmd.number_slot() {
            Some(slot) => shape.replace(&format!("{{{}}}", slot.name), NUMBER),
            None => shape.to_string(),
        };
        self.shapes.remove(&index_form);
        Ok(())
    }

    /// Load learned shapes. A shape that no longer fits — its command was
    /// renamed, a slot removed, or a phrase now claims it — is dropped and
    /// reported, not fatal: the file a person wrote wins over what the
    /// machine learned.
    pub fn load_learned(&mut self, source: &str) -> Vec<String> {
        let mut warnings = Vec::new();
        let Ok(root) = serde_json::from_str::<Value>(source) else {
            return vec!["learned phrases: not JSON, ignored".into()];
        };
        let Some(map) = root.get("learned").and_then(Value::as_object) else {
            return warnings;
        };
        for (command, shapes) in map {
            let Some(index) = self.command_index(command) else {
                warnings.push(format!(
                    "learned phrases for {command}, which no longer exists"
                ));
                continue;
            };
            for shape in shapes
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let cmd = &self.commands[index];
                let index_form = match cmd.number_slot() {
                    Some(slot) => shape.replace(&format!("{{{}}}", slot.name), NUMBER),
                    None => shape.to_string(),
                };
                let words: Vec<String> = index_form.split(' ').map(str::to_string).collect();
                if let Err(e) = self.check_shape(cmd, &words) {
                    warnings.push(format!("learned {shape:?} for {command} dropped: {e}"));
                    continue;
                }
                if let Err(e) = self.learn(command, &index_form) {
                    warnings.push(format!("learned {shape:?} dropped: {e}"));
                }
            }
        }
        warnings
    }

    pub fn learned_json(&self) -> Value {
        let map: Map<String, Value> = self
            .commands
            .iter()
            .filter(|c| !c.learned.is_empty())
            .map(|c| (c.name.clone(), json!(c.learned)))
            .collect();
        json!({ "learned": map })
    }

    /// The registry as a host shows it: names, shapes, slots.
    pub fn listing(&self) -> Value {
        let commands: Vec<Value> = self
            .commands
            .iter()
            .map(|c| {
                let slots: Map<String, Value> = c
                    .slots
                    .iter()
                    .map(|s| {
                        let spec = match &s.kind {
                            SlotKind::Choice {
                                values,
                                many,
                                default,
                            } => json!({"values": values, "many": many, "default": default}),
                            SlotKind::Number { default } => {
                                json!({"type": "number", "default": default})
                            }
                        };
                        (s.name.clone(), spec)
                    })
                    .collect();
                json!({
                    "name": c.name,
                    "description": c.description,
                    "phrases": c.phrases.iter().map(|p| c.render(p)).collect::<Vec<_>>(),
                    "learned": c.learned,
                    "slots": slots,
                })
            })
            .collect();
        json!(commands)
    }

    /// The commands, described for the LLM fallback's system prompt.
    pub fn describe(&self) -> String {
        let mut out = String::new();
        for c in &self.commands {
            out.push_str(&format!("- {}", c.name));
            if let Some(d) = &c.description {
                out.push_str(&format!(": {d}"));
            }
            out.push('\n');
            let examples: Vec<String> = c
                .phrases
                .iter()
                .chain(&c.learned)
                .take(6)
                .map(|p| format!("\"{}\"", c.render(p)))
                .collect();
            out.push_str(&format!("    said like: {}\n", examples.join(", ")));
            for s in &c.slots {
                if let SlotKind::Choice { values, .. } = &s.kind {
                    out.push_str(&format!(
                        "    {{{}}} is one of: {}\n",
                        s.name,
                        values.join(", ")
                    ));
                }
            }
        }
        out
    }

    pub fn names(&self) -> Vec<String> {
        self.commands.iter().map(|c| c.name.clone()).collect()
    }
}

/// Values found → the command's slots, or why not.
fn bind(command: &Command, found: &Found) -> Result<Vec<(String, Value)>, Reason> {
    let mut out = Vec::new();
    for slot in &command.slots {
        let missing = || Reason::MissingSlot {
            command: command.name.clone(),
            slot: slot.name.clone(),
        };
        let value = match &slot.kind {
            SlotKind::Choice {
                values,
                many,
                default,
            } => {
                let mut heard: Vec<String> = Vec::new();
                for v in found.values.get(&slot.name).into_iter().flatten() {
                    if !heard.contains(v) {
                        heard.push(v.clone());
                    }
                }
                if heard.iter().any(|v| !values.contains(v)) {
                    return Err(Reason::InvalidSlot {
                        command: command.name.clone(),
                        slot: slot.name.clone(),
                    });
                }
                if heard.is_empty() {
                    match default {
                        Some(d) if *many => json!(d),
                        Some(d) => json!(d.first()),
                        None => return Err(missing()),
                    }
                } else if *many {
                    json!(heard)
                } else if heard.len() == 1 {
                    json!(heard[0])
                } else {
                    // "switch linux to mac": two targets for a slot of one.
                    return Err(Reason::InvalidSlot {
                        command: command.name.clone(),
                        slot: slot.name.clone(),
                    });
                }
            }
            SlotKind::Number { default } => match found.numbers.first().copied().or(*default) {
                Some(n) => json!(n),
                None => return Err(missing()),
            },
        };
        out.push((slot.name.clone(), value));
    }
    Ok(out)
}

/// Append, merging a list slot that repeats: "{devices} and {devices}" and
/// "{devices} {devices}" (a comma, before punctuation went) are one list.
fn push_collapsed(out: &mut Vec<String>, token: String, many: &HashSet<String>) {
    if is_placeholder(&token) && many.contains(placeholder_name(&token)) {
        if out.last() == Some(&token) {
            return;
        }
        let n = out.len();
        if n >= 2
            && out[n - 2] == token
            && (out[n - 1] == "and" || out[n - 1] == "or" || out[n - 1] == "plus")
        {
            out.pop();
            return;
        }
    }
    out.push(token);
}

/// `shape` is `known` with exactly one word added, and that word is neither
/// a placeholder nor a negation.
fn one_insertion(shape: &[String], known: &str) -> bool {
    let known: Vec<&str> = known.split(' ').collect();
    if shape.len() != known.len() + 1 {
        return false;
    }
    let split = shape
        .iter()
        .zip(&known)
        .position(|(a, b)| a != b)
        .unwrap_or(known.len());
    let extra = &shape[split];
    shape[split + 1..]
        .iter()
        .zip(&known[split..])
        .all(|(a, b)| a == b)
        && !is_placeholder(extra)
        && !NEGATION.contains(&extra.as_str())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn describe_target(slot: &str, target: &AliasTarget) -> String {
    match target {
        AliasTarget::Value(v) => format!("{slot}={v}"),
        AliasTarget::Group(vs) => format!("{slot}=[{}]", vs.join(", ")),
    }
}

fn parse_slot(name: &str, spec: &Value) -> Result<Slot, String> {
    if !valid_name(name) {
        return Err("names must be lowercase letters, digits and _".into());
    }
    if spec.get("type").and_then(Value::as_str) == Some("number") {
        let default = match spec.get("default") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_i64().ok_or("\"default\" must be a whole number")?),
        };
        return Ok(Slot {
            name: name.to_string(),
            kind: SlotKind::Number { default },
        });
    }
    let values: Vec<String> = spec
        .get("values")
        .and_then(Value::as_object)
        .ok_or("needs \"values\": {value: [words…]}, or \"type\": \"number\"")?
        .keys()
        .cloned()
        .collect();
    if values.is_empty() {
        return Err("\"values\" is empty".into());
    }
    if let Some(bad) = values.iter().find(|v| !valid_name(v)) {
        return Err(format!(
            "value {bad:?}: values must be lowercase letters, digits and _ — put \
             spoken forms in its list of words"
        ));
    }
    let many = spec.get("many").and_then(Value::as_bool).unwrap_or(false);
    let default = match spec.get("default") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !many => Some(vec![s.clone()]),
        Some(Value::Array(a)) if many => Some(
            a.iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or("\"default\" must be a list of values")?,
        ),
        Some(_) if many => return Err("\"default\" must be a list of values".into()),
        Some(_) => return Err("\"default\" must be one value".into()),
    };
    if let Some(d) = &default {
        if let Some(bad) = d.iter().find(|v| !values.contains(v)) {
            return Err(format!("default {bad:?} is not one of its values"));
        }
    }
    Ok(Slot {
        name: name.to_string(),
        kind: SlotKind::Choice {
            values,
            many,
            default,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The registry the feasibility test used, as a user would write it.
    pub(crate) const DESK: &str = r#"{
      "commands": [
        {
          "name": "kvm_switch",
          "description": "Move keyboard, mouse and monitors to another computer",
          "phrases": ["switch {devices} to {target}", "switch to {target}",
                      "move the right screen to the mac", "keyboard to linux"],
          "slots": {
            "devices": {
              "many": true,
              "default": ["keyboard", "mouse", "left_monitor", "right_monitor"],
              "values": {
                "keyboard": ["key board"],
                "mouse": [],
                "left_monitor": ["left screen", "left display", "left desktop", "left desk top"],
                "right_monitor": ["right screen", "right display", "right desktop", "right desk top"]
              },
              "groups": {
                "everything": ["keyboard", "mouse", "left_monitor", "right_monitor"],
                "both monitors": ["left_monitor", "right_monitor"]
              }
            },
            "target": {
              "values": {"linux": ["lennox", "tower", "linux box"],
                         "mac": ["mack", "macbook", "laptop"]}
            }
          }
        },
        {"name": "volume_down", "phrases": ["turn it down"]},
        {"name": "volume_up", "phrases": ["turn it up", "louder"]},
        {"name": "volume_set", "phrases": ["volume to {level}"],
         "slots": {"level": {"type": "number"}}},
        {"name": "mute", "phrases": ["mute"]},
        {"name": "unmute", "phrases": ["unmute"]},
        {"name": "media_pause", "phrases": ["pause the music"]},
        {"name": "media_play", "phrases": ["play"]},
        {"name": "media_next", "phrases": ["next song"]},
        {"name": "media_previous", "phrases": ["previous song"]},
        {"name": "lock_screen", "phrases": ["lock my screen"]},
        {"name": "open_app", "phrases": ["open {app}"],
         "slots": {"app": {"values": {"firefox": ["the browser"], "terminal": [],
                                      "spotify": [], "code": ["vs code", "editor"]}}}}
      ]
    }"#;

    pub(crate) fn desk() -> Registry {
        Registry::parse(DESK).expect("the example registry is valid")
    }

    fn matched(r: &Registry, text: &str) -> Match {
        match r.match_text(text) {
            Outcome::Matched(m) => m,
            other => panic!("{text:?} should match, got {other:?}"),
        }
    }

    fn unmatched(r: &Registry, text: &str) -> Reason {
        match r.match_text(text) {
            Outcome::Unmatched { reason, .. } => reason,
            other => panic!("{text:?} should not match, got {other:?}"),
        }
    }

    fn slot<'a>(m: &'a Match, name: &str) -> &'a Value {
        &m.slots.iter().find(|(n, _)| n == name).unwrap().1
    }

    #[test]
    fn the_sentence_this_was_built_for() {
        let m = matched(
            &desk(),
            "Switch the keyboard and mouse and right desktop to Linux.",
        );
        assert_eq!(m.command, "kvm_switch");
        assert_eq!(
            slot(&m, "devices"),
            &json!(["keyboard", "mouse", "right_monitor"])
        );
        assert_eq!(slot(&m, "target"), &json!("linux"));
        assert_eq!(m.shape, "switch {devices} to {target}");
    }

    /// One taught phrase covers every combination of slot values — the
    /// property that makes a handful of Try-screen phrases enough.
    #[test]
    fn a_phrase_with_literal_values_generalises() {
        let m = matched(&desk(), "move the left display to linux");
        assert_eq!(slot(&m, "devices"), &json!(["left_monitor"]));
        assert_eq!(slot(&m, "target"), &json!("linux"));
        let m = matched(&desk(), "mouse to the mac");
        assert_eq!(slot(&m, "devices"), &json!(["mouse"]));
        assert_eq!(m.via, Via::Phrase);
    }

    #[test]
    fn unnamed_devices_take_the_default_and_groups_expand() {
        let m = matched(&desk(), "switch to the Mack");
        assert_eq!(slot(&m, "target"), &json!("mac"));
        assert_eq!(slot(&m, "devices").as_array().unwrap().len(), 4);
        let m = matched(&desk(), "switch both monitors to linux");
        assert_eq!(
            slot(&m, "devices"),
            &json!(["left_monitor", "right_monitor"])
        );
    }

    #[test]
    fn numbers_fill_the_number_slot_and_render_by_name() {
        let r = desk();
        assert_eq!(slot(&matched(&r, "volume to 30"), "level"), &json!(30));
        let m = matched(&r, "volume to thirty five");
        assert_eq!(slot(&m, "level"), &json!(35));
        assert_eq!(m.shape, "volume to {level}");
    }

    #[test]
    fn one_extra_word_is_tolerated() {
        let r = desk();
        let m = matched(&r, "turn it down a bit");
        assert_eq!((m.command.as_str(), m.via), ("volume_down", Via::Fuzzy));
        assert_eq!(
            matched(&r, "move everything over to the laptop").via,
            Via::Fuzzy
        );
        assert_eq!(matched(&r, "unmute the sound").command, "unmute");
    }

    /// The test the fuzzy tier exists to pass: tolerance must not invert.
    #[test]
    fn a_negation_is_never_the_extra_word() {
        let r = desk();
        assert_eq!(unmatched(&r, "never mute"), Reason::NoMatch);
        assert_eq!(unmatched(&r, "don't lock my screen"), Reason::NoMatch);
        // "unmute" is a different word, not "mute" plus one.
        assert_eq!(matched(&r, "unmute").command, "unmute");
    }

    /// From the feasibility test's not-commands; zero false actions there.
    #[test]
    fn ordinary_talk_matches_nothing() {
        let r = desk();
        for text in [
            "I switched to linux last year and never looked back",
            "the mouse is broken again",
            "should I switch to a mac",
            "the right desktop has a nice wallpaper",
            "my laptop battery died yesterday",
            "the music at the party was too loud",
            "what time is it",
            "open photoshop",
        ] {
            assert!(
                matches!(r.match_text(text), Outcome::Unmatched { .. }),
                "{text:?} matched"
            );
        }
    }

    /// The mistake both LLMs made: an unregistered machine must not become
    /// the nearest registered one.
    #[test]
    fn an_unregistered_value_is_not_rounded_to_a_known_one() {
        assert!(matches!(
            desk().match_text("switch the keyboard to windows"),
            Outcome::Unmatched { .. }
        ));
    }

    #[test]
    fn two_values_for_a_single_slot_are_refused() {
        assert!(matches!(
            unmatched(&desk(), "switch linux to mac"),
            Reason::NoMatch | Reason::InvalidSlot { .. }
        ));
    }

    #[test]
    fn a_shape_claimed_twice_is_a_load_error() {
        let errors = Registry::parse(
            r#"{"commands": [
                {"name": "a", "phrases": ["lock it"]},
                {"name": "b", "phrases": ["lock it please"]}
            ]}"#,
        )
        .unwrap_err();
        assert!(errors[0].contains("would mean both a and b"), "{errors:?}");
    }

    #[test]
    fn a_word_naming_two_values_is_a_load_error() {
        let errors = Registry::parse(
            r#"{"commands": [
                {"name": "kvm", "phrases": ["switch to {target}"],
                 "slots": {"target": {"values": {"mac": ["laptop"]}}}},
                {"name": "open", "phrases": ["open {app}"],
                 "slots": {"app": {"values": {"mac": []}}}}
            ]}"#,
        )
        .unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("names two things")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_phrase_that_can_never_complete_is_a_load_error() {
        let errors = Registry::parse(
            r#"{"commands": [{"name": "kvm", "phrases": ["switch now"],
                 "slots": {"target": {"values": {"mac": []}}}}]}"#,
        )
        .unwrap_err();
        assert!(errors[0].contains("never says {target}"), "{errors:?}");
    }

    #[test]
    fn every_error_is_reported_at_once() {
        let errors = Registry::parse(
            r#"{"commands": [
                {"name": "Bad Name", "phrases": ["x"]},
                {"name": "ok", "phrases": []},
                {"name": "kvm", "phrases": ["go to {nowhere}"]}
            ]}"#,
        )
        .unwrap_err();
        assert_eq!(errors.len(), 3, "{errors:?}");
    }

    #[test]
    fn learning_a_shape_makes_it_match_and_survives_a_round_trip() {
        let mut r = desk();
        assert_eq!(unmatched(&r, "skip this song"), Reason::NoMatch);
        let (shape, _) = r.bind_to("media_next", "skip this song").unwrap();
        assert!(r.learn("media_next", &shape).unwrap());
        assert_eq!(matched(&r, "Skip this song.").via, Via::Learned);

        let saved = r.learned_json().to_string();
        let mut fresh = desk();
        assert!(fresh.load_learned(&saved).is_empty());
        assert_eq!(matched(&fresh, "skip this song").command, "media_next");

        fresh.unlearn("media_next", "skip this song").unwrap();
        assert_eq!(unmatched(&fresh, "skip this song"), Reason::NoMatch);
    }

    /// Learning generalises too: one taught KVM sentence covers the rest.
    #[test]
    fn a_learned_shape_generalises_over_values() {
        let mut r = desk();
        let (shape, m) = r
            .bind_to("kvm_switch", "give the linux box the keyboard and mouse")
            .unwrap();
        assert_eq!(shape, "give {target} {devices}");
        assert_eq!(slot(&m, "target"), &json!("linux"));
        r.learn("kvm_switch", &shape).unwrap();
        let m = matched(&r, "give the macbook the left screen");
        assert_eq!(slot(&m, "target"), &json!("mac"));
        assert_eq!(slot(&m, "devices"), &json!(["left_monitor"]));
    }

    #[test]
    fn teaching_cannot_steal_a_shape_or_skip_a_required_slot() {
        let mut r = desk();
        let (shape, _) = r.bind_to("media_play", "turn it down").unwrap();
        assert!(r
            .learn("media_play", &shape)
            .unwrap_err()
            .contains("would mean both"));
        assert!(r.bind_to("kvm_switch", "go over there").is_err());
    }

    #[test]
    fn wake_word_words_are_ignored_once_added() {
        let mut r = desk();
        assert!(matches!(
            r.match_text("jarvis switch to linux"),
            Outcome::Matched(_)
        ));
        r.add_filler(&["jarvis".into()]);
        assert_eq!(matched(&r, "hey jarvis, switch to linux").via, Via::Phrase);
    }

    #[test]
    fn filler_only_is_empty() {
        assert_eq!(unmatched(&desk(), "um, please"), Reason::Empty);
    }
}
