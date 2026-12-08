//! The Commands pane (AD-26): switch commands on, pick the command word,
//! try a command and see what it matched, teach what it missed.
//!
//! Like every pane, it never acts. Controls send a `Msg`; the controller calls
//! back with what is true. The list of commands is the core's, from its
//! `commands` event — the shell never parses phrases itself, so what this
//! pane shows is exactly what the matcher will do.

use crate::app::Msg;
use crate::commands::{self, WAKE_WORDS};
use crate::config::Settings;
use adw::prelude::*;
use gtk::gio;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub struct CommandsPage {
    pub page: adw::PreferencesPage,
    word_row: adw::ComboRow,
    word_button: gtk::Button,
    word_progress: gtk::ProgressBar,
    file_row: adw::ActionRow,
    error_row: adw::ActionRow,
    try_button: gtk::Button,
    try_status: adw::ActionRow,
    heard_row: adw::ActionRow,
    result_row: adw::ActionRow,
    teach_row: adw::ComboRow,
    teach_button: gtk::Button,
    teach_names: Rc<RefCell<Vec<String>>>,
    last_heard: Rc<RefCell<String>>,
    list_group: adw::PreferencesGroup,
    list_rows: RefCell<Vec<adw::ExpanderRow>>,
    updating: Rc<Cell<bool>>,
    send: Rc<dyn Fn(Msg)>,
}

impl CommandsPage {
    pub fn new(settings: &Settings, send: Rc<dyn Fn(Msg)>) -> CommandsPage {
        let updating = Rc::new(Cell::new(false));
        let page = adw::PreferencesPage::new();

        // ---- Listening ------------------------------------------------------
        let listen_group = adw::PreferencesGroup::builder()
            .title("Voice commands")
            .description(
                "Say the command word, then a command — “Hey Jarvis, switch the keyboard \
                 and mouse to linux”. Commands are never typed; each one runs the script \
                 you gave it.",
            )
            .build();
        let enabled_row = adw::SwitchRow::builder()
            .title("Listen for the command word")
            .subtitle("Keeps the microphone open while Raneen runs. Dictation is unchanged.")
            .active(settings.commands_enabled)
            .build();
        {
            let send = send.clone();
            enabled_row
                .connect_active_notify(move |row| send(Msg::SetCommandsEnabled(row.is_active())));
        }
        listen_group.add(&enabled_row);

        let word_row = adw::ComboRow::builder()
            .title("Command word")
            .model(&gtk::StringList::new(
                &WAKE_WORDS.iter().map(|w| w.title).collect::<Vec<_>>(),
            ))
            .selected(
                WAKE_WORDS
                    .iter()
                    .position(|w| w.name == settings.command_word)
                    .unwrap_or(0) as u32,
            )
            .build();
        let word_progress = gtk::ProgressBar::builder()
            .valign(gtk::Align::Center)
            .width_request(80)
            .visible(false)
            .build();
        let word_button = gtk::Button::builder()
            .label("Download")
            .valign(gtk::Align::Center)
            .css_classes(["suggested-action"])
            .visible(false)
            .build();
        word_row.add_suffix(&word_progress);
        word_row.add_suffix(&word_button);
        {
            let send = send.clone();
            let updating = updating.clone();
            word_row.connect_selected_notify(move |row| {
                if updating.get() {
                    return;
                }
                if let Some(word) = WAKE_WORDS.get(row.selected() as usize) {
                    send(Msg::SetCommandWord(word.name.to_string()));
                }
            });
        }
        {
            let send = send.clone();
            let word_row = word_row.clone();
            word_button.connect_clicked(move |_| {
                if let Some(word) = WAKE_WORDS.get(word_row.selected() as usize) {
                    send(Msg::DownloadWakeWord(word.name.to_string()));
                }
            });
        }
        listen_group.add(&word_row);

        let machine_row = adw::EntryRow::builder()
            .title("Name for scripts ($RANEEN_MACHINE)")
            .text(settings.machine())
            .show_apply_button(true)
            .build();
        {
            let send = send.clone();
            machine_row.connect_apply(move |row| send(Msg::SetMachineName(row.text().to_string())));
        }
        listen_group.add(&machine_row);
        page.add(&listen_group);

        // ---- Try ------------------------------------------------------------
        let try_group = adw::PreferencesGroup::builder()
            .title("Try a command")
            .description(
                "Press Try and say it the way you would. Nothing runs: you see what it \
                 heard and what it matched. If it missed, tell it what you meant and it \
                 learns that way of saying it.",
            )
            .build();
        let try_button = gtk::Button::builder()
            .label("Try")
            .valign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        {
            let send = send.clone();
            try_button.connect_clicked(move |_| send(Msg::TryCommand));
        }
        let try_status = adw::ActionRow::builder()
            .use_markup(false)
            .title("Ready to try")
            .subtitle("No wake word needed here")
            .build();
        try_status.add_prefix(&gtk::Image::from_icon_name(
            "audio-input-microphone-symbolic",
        ));
        try_status.add_suffix(&try_button);
        try_group.add(&try_status);

        let heard_row = adw::ActionRow::builder()
            .use_markup(false)
            .title("Heard")
            .subtitle("—")
            .subtitle_selectable(true)
            .visible(false)
            .build();
        try_group.add(&heard_row);
        let result_row = adw::ActionRow::builder()
            .use_markup(false)
            .title("Matched")
            .subtitle("—")
            .subtitle_lines(4)
            .subtitle_selectable(true)
            .visible(false)
            .build();
        try_group.add(&result_row);

        let teach_row = adw::ComboRow::builder()
            .title("It means")
            .model(&gtk::StringList::new(&[]))
            .visible(false)
            .build();
        let teach_button = gtk::Button::builder()
            .label("Learn")
            .valign(gtk::Align::Center)
            .build();
        teach_row.add_suffix(&teach_button);
        try_group.add(&teach_row);
        page.add(&try_group);

        // ---- The commands ---------------------------------------------------
        let file_group = adw::PreferencesGroup::builder()
            .title("Commands")
            .description(
                "Phrases, the words for each value, and the script each command runs live \
                 in one file. Edit it, then reload.",
            )
            .build();
        let file_row = adw::ActionRow::builder()
            .title("Commands file")
            .subtitle(commands::file().display().to_string())
            .activatable(true)
            .build();
        file_row.add_suffix(&gtk::Image::from_icon_name("document-edit-symbolic"));
        {
            let send = send.clone();
            file_row.connect_activated(move |_| send(Msg::OpenCommandsFile));
        }
        let reload = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text("Reload the commands file")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        {
            let send = send.clone();
            reload.connect_clicked(move |_| send(Msg::RestartCore));
        }
        file_group.set_header_suffix(Some(&reload));
        file_group.add(&file_row);
        let error_row = adw::ActionRow::builder()
            .use_markup(false)
            .title("The commands file has problems")
            .subtitle_lines(8)
            .subtitle_selectable(true)
            .css_classes(["error"])
            .visible(false)
            .build();
        error_row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
        file_group.add(&error_row);
        page.add(&file_group);

        let list_group = adw::PreferencesGroup::new();
        page.add(&list_group);

        // ---- Fallback -------------------------------------------------------
        let llm_group = adw::PreferencesGroup::builder()
            .title("Understanding other phrasings")
            .description(
                "Optional. When no phrase fits, ask a language model which command was \
                 meant — Ollama on this machine, a GPU box on your network, or any \
                 OpenAI-compatible server. Its answer is learned, so each new phrasing \
                 is asked about once. Use a model that does not “think”: qwen2.5:7b works.",
            )
            .build();
        let llm_url = adw::EntryRow::builder()
            .title("Server, up to /v1 — e.g. http://localhost:11434/v1")
            .text(&settings.command_llm_url)
            .show_apply_button(true)
            .build();
        let llm_model = adw::EntryRow::builder()
            .title("Model — e.g. qwen2.5:7b")
            .text(&settings.command_llm_model)
            .show_apply_button(true)
            .build();
        for row in [&llm_url, &llm_model] {
            let send = send.clone();
            let llm_url = llm_url.clone();
            let llm_model = llm_model.clone();
            row.connect_apply(move |_| {
                send(Msg::SetCommandLlm(
                    llm_url.text().to_string(),
                    llm_model.text().to_string(),
                ))
            });
        }
        llm_group.add(&llm_url);
        llm_group.add(&llm_model);
        page.add(&llm_group);

        let this = CommandsPage {
            page,
            word_row,
            word_button,
            word_progress,
            file_row,
            error_row,
            try_button,
            try_status,
            heard_row,
            result_row,
            teach_row,
            teach_button,
            teach_names: Rc::new(RefCell::new(Vec::new())),
            last_heard: Rc::new(RefCell::new(String::new())),
            list_group,
            list_rows: RefCell::new(Vec::new()),
            updating,
            send,
        };
        this.connect_teach();
        this.set_available(false, settings.commands_enabled);
        this
    }

    fn connect_teach(&self) {
        let send = self.send.clone();
        let names = self.teach_names.clone();
        let heard = self.last_heard.clone();
        let row = self.teach_row.clone();
        self.teach_button.connect_clicked(move |_| {
            let names = names.borrow();
            if let Some(command) = names.get(row.selected() as usize) {
                send(Msg::TeachCommand(command.clone(), heard.borrow().clone()));
            }
        });
    }

    /// Whether Try can work: the core is up with commands on.
    pub fn set_available(&self, ready: bool, enabled: bool) {
        self.try_button.set_sensitive(ready && enabled);
        if !enabled {
            self.try_status.set_title("Commands are off");
            self.try_status
                .set_subtitle("Switch on “Listen for the command word” above");
        } else if !ready {
            self.try_status.set_title("Starting…");
            self.try_status.set_subtitle("Loading the speech model");
        } else {
            self.try_status.set_title("Ready to try");
            self.try_status.set_subtitle("No wake word needed here");
        }
    }

    pub fn set_word(&self, name: &str, installed: bool, downloading: Option<f64>) {
        self.updating.set(true);
        if let Some(i) = WAKE_WORDS.iter().position(|w| w.name == name) {
            self.word_row.set_selected(i as u32);
        }
        self.updating.set(false);
        match downloading {
            Some(fraction) => {
                self.word_button.set_visible(false);
                self.word_progress.set_visible(true);
                self.word_progress.set_fraction(fraction);
                self.word_row.set_subtitle("Downloading…");
            }
            None => {
                self.word_progress.set_visible(false);
                self.word_button.set_visible(!installed);
                self.word_row.set_subtitle(if installed {
                    "Installed"
                } else {
                    "Not downloaded yet — about 3 MB"
                });
            }
        }
    }

    pub fn set_listening(&self) {
        self.try_status.set_title("Listening…");
        self.try_status.set_subtitle("Say a command now");
        self.try_button.set_sensitive(false);
    }

    pub fn show_match(&self, text: &str, name: &str, slots: &Value, via: &str, shape: &str) {
        self.try_done();
        self.show_heard(text);
        let slots = commands::describe_slots(slots);
        let script = commands::script_for(name)
            .map(|s| format!("\nwould run: {s}"))
            .unwrap_or_else(|| "\nno script set — add \"run\" to this command".into());
        let how = match via {
            "phrase" => "a phrase in the file",
            "learned" => "a learned phrase",
            "fuzzy" => "a phrase, with one extra word",
            "llm" => "the fallback model — learned now",
            other => other,
        };
        self.result_row.set_title(&format!("✓ {name}"));
        self.result_row.set_subtitle(&format!(
            "{}{}via {how} · as “{shape}”{script}",
            slots,
            if slots.is_empty() { "" } else { "\n" },
        ));
        self.result_row.set_visible(true);
        self.teach_row.set_visible(false);
    }

    pub fn show_unmatched(&self, text: &str, detail: &str, shape: &str) {
        self.try_done();
        self.show_heard(text);
        self.result_row.set_title("No command");
        self.result_row.set_subtitle(&if shape.is_empty() {
            detail.to_string()
        } else {
            format!("{detail} · as “{shape}”")
        });
        self.result_row.set_visible(true);
        // Teach only what was actually heard.
        let has_names = !self.teach_names.borrow().is_empty();
        self.teach_row
            .set_visible(!text.trim().is_empty() && has_names);
    }

    fn try_done(&self) {
        self.try_status.set_title("Ready to try");
        self.try_status
            .set_subtitle("Try again, or say it another way");
        self.try_button.set_sensitive(true);
    }

    fn show_heard(&self, text: &str) {
        *self.last_heard.borrow_mut() = text.to_string();
        self.heard_row.set_subtitle(if text.trim().is_empty() {
            "(nothing)"
        } else {
            text
        });
        self.heard_row.set_visible(true);
    }

    /// The core's `commands` event: the list, and any load error.
    pub fn set_listing(&self, listing: &Value) {
        let error = listing.get("error").and_then(Value::as_str);
        self.error_row.set_visible(error.is_some());
        if let Some(error) = error {
            self.error_row.set_subtitle(error);
        }
        self.file_row
            .set_subtitle(&commands::file().display().to_string());

        for row in self.list_rows.borrow_mut().drain(..) {
            self.list_group.remove(&row);
        }
        let mut names = Vec::new();
        for command in listing
            .get("commands")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = command["name"].as_str().unwrap_or("?").to_string();
            let phrases: Vec<String> = strings(&command["phrases"]);
            let learned: Vec<String> = strings(&command["learned"]);
            let row = adw::ExpanderRow::builder()
                .use_markup(false)
                .title(&name)
                .subtitle(phrases.first().cloned().unwrap_or_default())
                .build();
            for phrase in &phrases {
                let r = adw::ActionRow::builder()
                    .title(phrase)
                    .use_markup(false)
                    .build();
                r.add_prefix(&gtk::Image::from_icon_name("document-edit-symbolic"));
                row.add_row(&r);
            }
            for phrase in &learned {
                let r = adw::ActionRow::builder()
                    .title(phrase)
                    .subtitle("learned")
                    .use_markup(false)
                    .build();
                r.add_prefix(&gtk::Image::from_icon_name("starred-symbolic"));
                let forget = gtk::Button::builder()
                    .icon_name("user-trash-symbolic")
                    .tooltip_text("Forget this phrase")
                    .valign(gtk::Align::Center)
                    .css_classes(["flat"])
                    .build();
                {
                    let send = self.send.clone();
                    let name = name.clone();
                    let phrase = phrase.clone();
                    forget.connect_clicked(move |_| {
                        send(Msg::UnlearnCommand(name.clone(), phrase.clone()))
                    });
                }
                r.add_suffix(&forget);
                row.add_row(&r);
            }
            if let Some(script) = commands::script_for(&name) {
                let r = adw::ActionRow::builder()
                    .title("Runs")
                    .subtitle(&script)
                    .use_markup(false)
                    .subtitle_selectable(true)
                    .build();
                r.add_prefix(&gtk::Image::from_icon_name("utilities-terminal-symbolic"));
                row.add_row(&r);
            }
            self.list_group.add(&row);
            self.list_rows.borrow_mut().push(row);
            names.push(name);
        }
        self.teach_row.set_model(Some(&gtk::StringList::new(
            &names.iter().map(String::as_str).collect::<Vec<_>>(),
        )));
        *self.teach_names.borrow_mut() = names;
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// Open the commands file in the user's editor.
pub fn open_file(window: &gtk::Window, path: &std::path::Path) {
    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(path)));
    launcher.launch(Some(window), None::<&gio::Cancellable>, |_| {});
}
