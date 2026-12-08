//! The window: a libadwaita sidebar app with five panes.
//!
//! * **Home** — the orb, what state dictation is in, the shortcut, and the
//!   transcripts of this session. The Linux stand-in for the Mac's listening
//!   panel, which Wayland will not let us float over other windows (AD-24).
//! * **Dictation** — shortcut, trigger, typing, sounds, timing.
//! * **Commands** — voice commands (AD-26): the command word, Try, the list
//!   (`commands_page.rs`).
//! * **Microphone** — which input, and a meter while it is open.
//! * **Models** — the pinned catalogue (AD-21), with download and selection.
//!
//! The window never acts on its own. Every control sends a `Msg` to the
//! controller in `app.rs`, which owns the state and calls back into `Ui` to
//! show it. That keeps one place where "what is true" lives, which is the
//! lesson of the Mac's AppDelegate growing to a thousand lines.

use crate::app::Msg;
use crate::catalog::{self, Model};
use crate::config::{Insertion, Settings, Trigger};
use crate::tray::Look;
use adw::prelude::*;
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::rc::Rc;

const MARK_PATH: &str = include_str!("mark.path");

// ---------------------------------------------------------------------------
// Public surface
// ---------------------------------------------------------------------------

/// A banner across the top of Home: one problem at a time, with the one
/// action that fixes it.
#[derive(Clone)]
pub struct BannerSpec {
    pub title: String,
    pub button: Option<(String, Msg)>,
}

#[derive(Clone, Debug, Default)]
pub enum DownloadState {
    #[default]
    None,
    Running(f64),
    Failed(String),
}

pub struct Ui {
    pub window: adw::ApplicationWindow,
    list: gtk::ListBox,
    page_names: Vec<String>,
    toasts: adw::ToastOverlay,
    banner: adw::Banner,
    banner_action: Rc<RefCell<Option<Msg>>>,
    orb: Rc<RefCell<OrbState>>,
    status_pill: gtk::Label,
    hero_title: gtk::Label,
    hint_before: gtk::Label,
    hint_key: gtk::Label,
    hint_after: gtk::Label,
    latest: gtk::Label,
    partial: gtk::Label,
    copy_latest: gtk::Button,
    history: adw::PreferencesGroup,
    history_rows: RefCell<Vec<adw::ActionRow>>,
    shortcut_row: adw::ActionRow,
    shortcut_key: gtk::Label,
    keyboard_row: adw::ActionRow,
    extension_row: adw::ActionRow,
    extension_button: gtk::Button,
    keyboard_button: gtk::Button,
    device_row: adw::ComboRow,
    device_names: RefCell<Vec<String>>,
    updating: Rc<Cell<bool>>,
    meter: gtk::LevelBar,
    mic_row: adw::ActionRow,
    model_rows: HashMap<&'static str, ModelRow>,
    language_row: adw::ComboRow,
    engine_label: gtk::Label,
    pub commands: crate::commands_page::CommandsPage,
}

const LANGUAGES: &[(&str, &str)] = &[
    ("auto", "Detect automatically"),
    ("en", "English"),
    ("ar", "Arabic"),
    ("ur", "Urdu"),
    ("hi", "Hindi"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("nl", "Dutch"),
    ("tr", "Turkish"),
    ("ru", "Russian"),
    ("zh", "Chinese"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
];

impl Ui {
    pub fn build(
        app: &adw::Application,
        settings: &Settings,
        tx: async_channel::Sender<Msg>,
    ) -> Ui {
        let send = {
            let tx = tx.clone();
            Rc::new(move |msg: Msg| {
                let _ = tx.send_blocking(msg);
            })
        };
        let updating = Rc::new(Cell::new(false));

        // ---- Home -----------------------------------------------------------
        let orb = Rc::new(RefCell::new(OrbState::default()));
        let orb_area = orb_widget(orb.clone());

        let status_pill = gtk::Label::builder()
            .label("STARTING")
            .css_classes(["status-pill"])
            .halign(gtk::Align::Center)
            .build();
        let hero_title = gtk::Label::builder()
            .label("Getting ready…")
            .css_classes(["hero-title"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        let hint_before = gtk::Label::builder().css_classes(["hero-subtitle"]).build();
        let hint_key = gtk::Label::builder()
            .css_classes(["keycap"])
            .visible(false)
            .build();
        let hint_after = gtk::Label::builder().css_classes(["hero-subtitle"]).build();
        let hint = gtk::Box::builder()
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        hint.append(&hint_before);
        hint.append(&hint_key);
        hint.append(&hint_after);

        let latest = gtk::Label::builder()
            .label("Your words will appear here.")
            .css_classes(["transcript-text", "dim-label"])
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .selectable(true)
            .hexpand(true)
            .build();
        let partial = gtk::Label::builder()
            .css_classes(["transcript-partial"])
            .wrap(true)
            .xalign(0.0)
            .visible(false)
            .build();
        let copy_latest = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Copy")
            .valign(gtk::Align::Start)
            .css_classes(["flat", "circular"])
            .sensitive(false)
            .build();
        {
            let latest = latest.clone();
            let send = send.clone();
            copy_latest.connect_clicked(move |button| {
                button.clipboard().set_text(&latest.text());
                send(Msg::Toast("Copied".into()));
            });
        }
        let card_text = gtk::Box::new(gtk::Orientation::Vertical, 6);
        card_text.append(&latest);
        card_text.append(&partial);
        let card = gtk::Box::builder()
            .css_classes(["card", "transcript-card"])
            .spacing(12)
            .build();
        card.append(&card_text);
        card.append(&copy_latest);

        let history = adw::PreferencesGroup::builder()
            .title("Earlier")
            .visible(false)
            .build();

        let home_column = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(14)
            .margin_top(28)
            .margin_bottom(28)
            .margin_start(18)
            .margin_end(18)
            .build();
        home_column.append(&orb_area);
        home_column.append(&status_pill);
        home_column.append(&hero_title);
        home_column.append(&hint);
        let spacer = gtk::Box::builder().height_request(12).build();
        home_column.append(&spacer);
        home_column.append(&card);
        home_column.append(&history);
        let home_clamp = adw::Clamp::builder()
            .maximum_size(600)
            .child(&home_column)
            .build();
        let home_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&home_clamp)
            .vexpand(true)
            .build();

        let banner = adw::Banner::new("");
        let banner_action: Rc<RefCell<Option<Msg>>> = Rc::new(RefCell::new(None));
        {
            let action = banner_action.clone();
            let send = send.clone();
            banner.connect_button_clicked(move |_| {
                if let Some(msg) = action.borrow().clone() {
                    send(msg);
                }
            });
        }

        // ---- Dictation --------------------------------------------------------
        let dictation = adw::PreferencesPage::new();

        let shortcut_group = adw::PreferencesGroup::builder()
            .title("Shortcut")
            .description(
                "Works in every app. Your desktop decides the final key — change it at any time.",
            )
            .build();
        let shortcut_key = gtk::Label::builder()
            .css_classes(["keycap"])
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let change_shortcut = gtk::Button::builder()
            .label("Change…")
            .valign(gtk::Align::Center)
            .build();
        {
            let send = send.clone();
            change_shortcut.connect_clicked(move |_| send(Msg::ConfigureShortcut));
        }
        let shortcut_row = adw::ActionRow::builder()
            .title("Dictation shortcut")
            .subtitle("Asking your desktop…")
            .build();
        shortcut_row.add_suffix(&shortcut_key);
        shortcut_row.add_suffix(&change_shortcut);
        shortcut_group.add(&shortcut_row);

        let trigger_row = adw::ComboRow::builder()
            .title("How dictation starts")
            .model(&gtk::StringList::new(
                &Trigger::ALL.iter().map(|t| t.label()).collect::<Vec<_>>(),
            ))
            .selected(
                Trigger::ALL
                    .iter()
                    .position(|t| *t == settings.trigger)
                    .unwrap_or(0) as u32,
            )
            .build();
        {
            let send = send.clone();
            trigger_row.connect_selected_notify(move |row| {
                if let Some(t) = Trigger::ALL.get(row.selected() as usize) {
                    send(Msg::SetTrigger(*t));
                }
            });
        }
        shortcut_group.add(&trigger_row);
        dictation.add(&shortcut_group);

        let typing_group = adw::PreferencesGroup::builder()
            .title("Typing")
            .description("Raneen types what you said into the window you are working in.")
            .build();
        let type_row = adw::SwitchRow::builder()
            .title("Type into the focused window")
            .subtitle("Off: transcripts only appear here, ready to copy")
            .active(settings.insertion == Insertion::Type)
            .build();
        {
            let send = send.clone();
            type_row.connect_active_notify(move |row| {
                send(Msg::SetInsertion(if row.is_active() {
                    Insertion::Type
                } else {
                    Insertion::Off
                }));
            });
        }
        typing_group.add(&type_row);
        let keyboard_button = gtk::Button::builder()
            .label("Allow")
            .valign(gtk::Align::Center)
            .css_classes(["suggested-action"])
            .build();
        {
            let send = send.clone();
            keyboard_button.connect_clicked(move |_| send(Msg::AllowTyping));
        }
        let keyboard_row = adw::ActionRow::builder()
            .title("Keyboard access")
            .subtitle("Not allowed yet — your desktop will ask once")
            .build();
        keyboard_row.add_suffix(&keyboard_button);
        typing_group.add(&keyboard_row);
        let space_row = adw::SwitchRow::builder()
            .title("Add a space after each phrase")
            .subtitle("So one phrase does not run into the next")
            .active(settings.trailing_space)
            .build();
        {
            let send = send.clone();
            space_row
                .connect_active_notify(move |row| send(Msg::SetTrailingSpace(row.is_active())));
        }
        typing_group.add(&space_row);
        dictation.add(&typing_group);

        let pill_group = adw::PreferencesGroup::builder()
            .title("On-screen indicator")
            .description("A small pill near the bottom of the screen while Raneen listens and transcribes. It never takes focus, so your words still go to your window.")
            .build();
        let pill_row = adw::SwitchRow::builder()
            .title("Show the floating indicator")
            .active(settings.floating_indicator)
            .build();
        {
            let send = send.clone();
            pill_row.connect_active_notify(move |row| send(Msg::SetIndicator(row.is_active())));
        }
        pill_group.add(&pill_row);
        let extension_button = gtk::Button::builder()
            .label("Enable")
            .valign(gtk::Align::Center)
            .css_classes(["suggested-action"])
            .visible(false)
            .build();
        {
            let send = send.clone();
            extension_button.connect_clicked(move |_| send(Msg::EnableIndicator));
        }
        let extension_row = adw::ActionRow::builder()
            .title("GNOME Shell extension")
            .subtitle("Checking…")
            .subtitle_lines(3)
            .build();
        extension_row.add_suffix(&extension_button);
        pill_row
            .bind_property("active", &extension_row, "sensitive")
            .sync_create()
            .build();
        pill_group.add(&extension_row);
        dictation.add(&pill_group);

        let sound_group = adw::PreferencesGroup::builder().title("Sounds").build();
        let earcon_row = adw::SwitchRow::builder()
            .title("Play start and stop sounds")
            .subtitle("A short rising tone when listening starts, falling when it stops")
            .active(settings.earcons)
            .build();
        {
            let send = send.clone();
            earcon_row.connect_active_notify(move |row| send(Msg::SetEarcons(row.is_active())));
        }
        sound_group.add(&earcon_row);
        let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.02, 0.6, 0.01);
        volume.set_value(settings.earcon_volume);
        volume.set_hexpand(true);
        volume.set_width_request(180);
        volume.set_valign(gtk::Align::Center);
        {
            let send = send.clone();
            volume.connect_value_changed(move |scale| send(Msg::SetVolume(scale.value())));
        }
        let preview = gtk::Button::builder()
            .icon_name("media-playback-start-symbolic")
            .tooltip_text("Play")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        {
            let send = send.clone();
            preview.connect_clicked(move |_| send(Msg::PreviewEarcon));
        }
        let volume_row = adw::ActionRow::builder().title("Volume").build();
        volume_row.add_suffix(&volume);
        volume_row.add_suffix(&preview);
        earcon_row
            .bind_property("active", &volume_row, "sensitive")
            .sync_create()
            .build();
        sound_group.add(&volume_row);
        dictation.add(&sound_group);

        let timing_group = adw::PreferencesGroup::builder()
            .title("Timing")
            .description("How long a pause ends a phrase when the shortcut is not held, and the longest single phrase.")
            .build();
        let pause_row = adw::SpinRow::builder()
            .title("Pause that ends a phrase")
            .subtitle("Seconds of silence")
            .adjustment(&gtk::Adjustment::new(
                settings.silence_frames as f64 * 0.08,
                0.24,
                4.0,
                0.08,
                0.4,
                0.0,
            ))
            .digits(2)
            .build();
        {
            let send = send.clone();
            pause_row.connect_value_notify(move |row| {
                send(Msg::SetSilenceFrames((row.value() / 0.08).round() as u32));
            });
        }
        timing_group.add(&pause_row);
        let max_row = adw::SpinRow::builder()
            .title("Longest phrase")
            .subtitle("Seconds before a phrase is cut and transcribed")
            .adjustment(&gtk::Adjustment::new(
                settings.max_seconds,
                5.0,
                120.0,
                5.0,
                10.0,
                0.0,
            ))
            .digits(0)
            .build();
        {
            let send = send.clone();
            max_row.connect_value_notify(move |row| send(Msg::SetMaxSeconds(row.value())));
        }
        timing_group.add(&max_row);
        dictation.add(&timing_group);

        let app_group = adw::PreferencesGroup::builder().title("Background").build();
        let bg_row = adw::SwitchRow::builder()
            .title("Keep running when the window is closed")
            .subtitle("The shortcut keeps working; open Raneen again to see this window")
            .active(settings.run_in_background)
            .build();
        {
            let send = send.clone();
            bg_row.connect_active_notify(move |row| send(Msg::SetRunInBackground(row.is_active())));
        }
        app_group.add(&bg_row);
        dictation.add(&app_group);

        // ---- Commands ---------------------------------------------------------
        let commands = crate::commands_page::CommandsPage::new(settings, send.clone());

        // ---- Microphone -------------------------------------------------------
        let microphone = adw::PreferencesPage::new();
        let input_group = adw::PreferencesGroup::builder()
            .title("Input")
            .description("Raneen opens the microphone only while it is listening.")
            .build();
        let device_row = adw::ComboRow::builder()
            .title("Microphone")
            .model(&gtk::StringList::new(&["System default"]))
            .build();
        {
            let send = send.clone();
            let updating = updating.clone();
            device_row.connect_selected_notify(move |row| {
                if updating.get() {
                    return;
                }
                let name = row
                    .selected_item()
                    .and_downcast::<gtk::StringObject>()
                    .map(|s| s.string().to_string())
                    .unwrap_or_default();
                send(Msg::SetDevice(if row.selected() == 0 {
                    String::new()
                } else {
                    name
                }));
            });
        }
        let refresh = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text("Look for microphones again")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        {
            let send = send.clone();
            refresh.connect_clicked(move |_| send(Msg::RefreshDevices));
        }
        input_group.set_header_suffix(Some(&refresh));
        input_group.add(&device_row);
        let meter = gtk::LevelBar::builder()
            .min_value(0.0)
            .max_value(1.0)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .width_request(200)
            .build();
        meter.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_LOW));
        meter.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_HIGH));
        meter.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_FULL));
        let mic_row = adw::ActionRow::builder()
            .title("Level")
            .subtitle("Closed — hold the shortcut to see it move")
            .build();
        mic_row.add_suffix(&meter);
        input_group.add(&mic_row);
        microphone.add(&input_group);

        let desk_group = adw::PreferencesGroup::builder()
            .title("Desk mic")
            .description("One good microphone for every computer on your desk.")
            .build();
        let tag = gtk::Label::builder()
            .label("PLANNED")
            .css_classes(["tag"])
            .valign(gtk::Align::Center)
            .build();
        let desk_row = adw::ActionRow::builder()
            .title("Raneen Desk Mic on the network")
            .subtitle("Use the ReSpeaker array on your Raspberry Pi from this computer, with the system microphone as the fallback.")
            .subtitle_lines(3)
            .sensitive(false)
            .build();
        desk_row.add_prefix(&gtk::Image::from_icon_name("network-wireless-symbolic"));
        desk_row.add_suffix(&tag);
        desk_group.add(&desk_row);
        microphone.add(&desk_group);

        // ---- Models -----------------------------------------------------------
        let models = adw::PreferencesPage::new();
        let lang_group = adw::PreferencesGroup::builder()
            .title("Language")
            .description("English-only models are faster and more accurate in English. For anything else, pick a model from “Every language”.")
            .build();
        let language_row = adw::ComboRow::builder()
            .title("Spoken language")
            .model(&gtk::StringList::new(
                &LANGUAGES.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            ))
            .selected(
                LANGUAGES
                    .iter()
                    .position(|(code, _)| *code == settings.language)
                    .unwrap_or(1) as u32,
            )
            .build();
        {
            let send = send.clone();
            let updating = updating.clone();
            language_row.connect_selected_notify(move |row| {
                if updating.get() {
                    return;
                }
                if let Some((code, _)) = LANGUAGES.get(row.selected() as usize) {
                    send(Msg::SetLanguage(code.to_string()));
                }
            });
        }
        lang_group.add(&language_row);
        models.add(&lang_group);

        let mut model_rows = HashMap::new();
        for (title, multilingual) in [("English", false), ("Every language", true)] {
            let group = adw::PreferencesGroup::builder().title(title).build();
            for model in catalog::ALL
                .iter()
                .filter(|m| m.multilingual == multilingual)
            {
                let row = ModelRow::new(model, send.clone());
                group.add(&row.row);
                model_rows.insert(model.filename, row);
            }
            models.add(&group);
        }
        let folder_group = adw::PreferencesGroup::new();
        let folder_row = adw::ActionRow::builder()
            .title("Model folder")
            .subtitle(catalog::models_dir().display().to_string())
            .activatable(true)
            .build();
        folder_row.add_suffix(&gtk::Image::from_icon_name("folder-open-symbolic"));
        folder_row.connect_activated(|row| {
            let dir = catalog::models_dir();
            let _ = std::fs::create_dir_all(&dir);
            let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(dir)));
            let window = row.root().and_downcast::<gtk::Window>();
            launcher.launch(window.as_ref(), None::<&gio::Cancellable>, |_| {});
        });
        let engine_label = gtk::Label::builder()
            .css_classes(["dim-label", "caption"])
            .valign(gtk::Align::Center)
            .build();
        folder_group.add(&folder_row);
        folder_group.set_header_suffix(Some(&engine_label));
        models.add(&folder_group);

        // ---- Frame: sidebar + content -----------------------------------------
        let pages: Vec<(&str, &str, gtk::Widget)> = vec![
            (
                "Home",
                "audio-input-microphone-symbolic",
                home_scroll.upcast(),
            ),
            ("Dictation", "input-keyboard-symbolic", dictation.upcast()),
            (
                "Commands",
                "utilities-terminal-symbolic",
                commands.page.clone().upcast(),
            ),
            ("Microphone", "audio-card-symbolic", microphone.upcast()),
            ("Models", "folder-download-symbolic", models.upcast()),
        ];
        let content_pages: Vec<adw::NavigationPage> = pages
            .iter()
            .enumerate()
            .map(|(i, (title, _, child))| {
                let toolbar = adw::ToolbarView::new();
                toolbar.add_top_bar(&adw::HeaderBar::new());
                if i == 0 {
                    toolbar.add_top_bar(&banner);
                }
                toolbar.set_content(Some(child));
                adw::NavigationPage::builder()
                    .title(*title)
                    .tag(title.to_lowercase())
                    .child(&toolbar)
                    .build()
            })
            .collect();

        let list = gtk::ListBox::builder()
            .css_classes(["navigation-sidebar"])
            .selection_mode(gtk::SelectionMode::Browse)
            .build();
        for (title, icon, _) in &pages {
            let row_box = gtk::Box::builder()
                .spacing(12)
                .margin_top(9)
                .margin_bottom(9)
                .margin_start(6)
                .build();
            row_box.append(&gtk::Image::from_icon_name(icon));
            row_box.append(&gtk::Label::new(Some(title)));
            list.append(&row_box);
        }

        let brand = gtk::Box::builder().spacing(8).build();
        let logo = gtk::Image::builder()
            .icon_name(crate::portal::APP_ID)
            .pixel_size(22)
            .build();
        brand.append(&logo);
        brand.append(
            &gtk::Label::builder()
                .label("Raneen")
                .css_classes(["brand-title"])
                .build(),
        );
        let menu = gio::Menu::new();
        menu.append(Some("Keyboard Shortcuts"), Some("app.shortcuts"));
        menu.append(Some("About Raneen"), Some("app.about"));
        menu.append(Some("Quit"), Some("app.quit"));
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .primary(true)
            .tooltip_text("Main Menu")
            .build();
        let sidebar_header = adw::HeaderBar::builder().title_widget(&brand).build();
        sidebar_header.pack_end(&menu_button);
        let sidebar_toolbar = adw::ToolbarView::new();
        sidebar_toolbar.add_top_bar(&sidebar_header);
        sidebar_toolbar.set_content(Some(&list));
        let sidebar = adw::NavigationPage::builder()
            .title("Raneen")
            .child(&sidebar_toolbar)
            .build();

        let split = adw::NavigationSplitView::builder()
            .sidebar(&sidebar)
            .content(&content_pages[0])
            .min_sidebar_width(200.0)
            .max_sidebar_width(240.0)
            .build();
        {
            let split = split.clone();
            let content_pages = content_pages.clone();
            list.connect_row_selected(move |_, row| {
                if let Some(row) = row {
                    if let Some(page) = content_pages.get(row.index() as usize) {
                        split.set_content(Some(page));
                        split.set_show_content(true);
                    }
                }
            });
        }
        list.select_row(list.row_at_index(0).as_ref());

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&split));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Raneen")
            .default_width(940)
            .default_height(700)
            .width_request(360)
            .height_request(480)
            .content(&toasts)
            .build();
        let breakpoint = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 640sp").expect("valid breakpoint"),
        );
        breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(breakpoint);

        let page_names: Vec<String> = pages.iter().map(|(t, _, _)| t.to_lowercase()).collect();

        Ui {
            window,
            list,
            page_names,
            toasts,
            banner,
            banner_action,
            orb,
            status_pill,
            hero_title,
            hint_before,
            hint_key,
            hint_after,
            latest,
            partial,
            copy_latest,
            history,
            history_rows: RefCell::new(Vec::new()),
            shortcut_row,
            shortcut_key,
            keyboard_row,
            extension_row,
            extension_button,
            keyboard_button,
            device_row,
            device_names: RefCell::new(Vec::new()),
            updating,
            meter,
            mic_row,
            model_rows,
            language_row,
            engine_label,
            commands,
        }
    }

    /// Select a pane by name: used by `--page`, so every pane can be
    /// rendered without clicking (README, "Looking at it").
    pub fn select_page(&self, name: &str) {
        if let Some(i) = self.page_names.iter().position(|n| n == name) {
            self.list
                .select_row(self.list.row_at_index(i as i32).as_ref());
        }
    }

    pub fn toast(&self, text: &str) {
        self.toasts
            .add_toast(adw::Toast::builder().title(text).timeout(2).build());
    }

    pub fn set_banner(&self, spec: Option<BannerSpec>) {
        match spec {
            Some(spec) => {
                self.banner.set_title(&spec.title);
                match spec.button {
                    Some((label, msg)) => {
                        self.banner.set_button_label(Some(&label));
                        *self.banner_action.borrow_mut() = Some(msg);
                    }
                    None => {
                        self.banner.set_button_label(None);
                        *self.banner_action.borrow_mut() = None;
                    }
                }
                self.banner.set_revealed(true);
            }
            None => self.banner.set_revealed(false),
        }
    }

    /// The headline state. `title` is the big line; the pill is the one-word
    /// version of `look`.
    pub fn set_look(&self, look: Look, title: &str) {
        self.orb.borrow_mut().look = look;
        if look != Look::Listening {
            self.orb.borrow_mut().target = 0.0;
        }
        self.hero_title.set_label(title);
        let (text, class) = match look {
            Look::Idle => ("READY", None),
            Look::Listening => ("LISTENING", Some("listening")),
            Look::Thinking => ("TRANSCRIBING", Some("thinking")),
            Look::Error => ("PROBLEM", Some("error")),
        };
        self.status_pill.set_label(text);
        for c in ["listening", "thinking", "error"] {
            self.status_pill.remove_css_class(c);
        }
        if let Some(c) = class {
            self.status_pill.add_css_class(c);
        }
    }

    pub fn set_starting(&self, title: &str) {
        self.set_look(Look::Idle, title);
        self.status_pill.set_label("STARTING");
    }

    /// Not a fault: something to do before dictation can start (first run,
    /// a model downloading). Neutral, not the red of a real problem.
    pub fn set_setup(&self, title: &str) {
        self.set_look(Look::Idle, title);
        self.status_pill.set_label("SETUP");
    }

    /// The line under the headline: how to start dictating right now.
    pub fn set_hint(&self, trigger: Trigger, shortcut: Option<&str>) {
        let key = shortcut.filter(|s| !s.is_empty());
        let (before, after) = match (trigger, key) {
            (Trigger::Vad, _) => ("Just start talking", ""),
            (Trigger::Hold, Some(_)) => ("Hold", "and speak"),
            (Trigger::Toggle, Some(_)) => ("Press", "and speak — a pause ends the phrase"),
            (_, None) => ("Set a shortcut in Dictation to start", ""),
        };
        self.hint_before.set_label(before);
        self.hint_after.set_label(after);
        self.hint_after.set_visible(!after.is_empty());
        match key.filter(|_| trigger.uses_shortcut()) {
            Some(k) => {
                self.hint_key.set_label(&pretty_shortcut(k));
                self.hint_key.set_visible(true);
            }
            None => self.hint_key.set_visible(false),
        }
    }

    pub fn set_shortcut(&self, description: Option<&str>, error: Option<&str>) {
        match (description.filter(|d| !d.is_empty()), error) {
            (Some(d), _) => {
                self.shortcut_row
                    .set_subtitle("Hold it to talk, or press it to toggle");
                self.shortcut_key.set_label(&pretty_shortcut(d));
                self.shortcut_key.set_visible(true);
            }
            (None, Some(e)) => {
                self.shortcut_row.set_subtitle(e);
                self.shortcut_key.set_visible(false);
            }
            (None, None) => {
                self.shortcut_row
                    .set_subtitle("Not set — choose one with Change…");
                self.shortcut_key.set_visible(false);
            }
        }
    }

    pub fn set_keyboard(&self, granted: bool, detail: Option<&str>) {
        if granted {
            self.keyboard_row
                .set_subtitle("Allowed — Raneen can type for you");
            self.keyboard_button.set_visible(false);
        } else {
            self.keyboard_row
                .set_subtitle(detail.unwrap_or("Not allowed yet — your desktop will ask once"));
            self.keyboard_button.set_visible(true);
        }
    }

    pub fn set_extension(&self, state: crate::indicator::ExtensionState) {
        use crate::indicator::ExtensionState::*;
        let (text, button): (String, Option<&str>) = match state {
            Active => ("Installed and running".into(), None),
            Inactive => ("Installed but switched off".into(), Some("Enable")),
            AllOff => (
                "All extensions are switched off for your desktop (the switch at the top of the Extensions app), so this one cannot run either.".into(),
                Some("Turn on"),
            ),
            Missing => (
                "Not loaded yet. Run `make install` in apps/raneen-linux, then log out and back in once — GNOME only looks for new extensions at login.".into(),
                Some("Check again"),
            ),
            Broken(error) => (
                format!("GNOME could not load it: {error}. After updating it, log out and back in — GNOME keeps the old code until then."),
                Some("Check again"),
            ),
            NoShell => (
                "Needs GNOME Shell. On other desktops the tray and sounds carry the same states.".into(),
                None,
            ),
        };
        self.extension_row.set_subtitle(&text);
        match button {
            Some(label) => {
                self.extension_button.set_label(label);
                self.extension_button.set_visible(true);
            }
            None => self.extension_button.set_visible(false),
        }
    }

    /// Four RMS blocks per frame, scaled the way the Mac's `LevelStream` does
    /// it so a voice fills the same share of the meter on both platforms.
    pub fn push_levels(&self, rms: &[i32]) -> f64 {
        let mut orb = self.orb.borrow_mut();
        for &level in rms {
            orb.ceiling = (orb.ceiling * 0.993).max(900.0).max(level as f64);
            let above = level as f64 - 60.0;
            let value = if above > 0.0 {
                (above / (orb.ceiling - 60.0).max(1.0)).sqrt().min(1.0)
            } else {
                0.0
            };
            orb.target = value;
        }
        let target = orb.target;
        drop(orb);
        self.meter.set_value(target);
        target
    }

    pub fn set_mic_open(&self, open: bool, device: &str) {
        let name = if device.is_empty() {
            "System default"
        } else {
            device
        };
        if open {
            self.mic_row.set_subtitle(&format!("Open · {name}"));
        } else {
            self.mic_row
                .set_subtitle("Closed — hold the shortcut to see it move");
            self.meter.set_value(0.0);
            self.orb.borrow_mut().target = 0.0;
        }
    }

    pub fn set_partial(&self, text: &str) {
        self.partial.set_label(text);
        self.partial.set_visible(!text.is_empty());
    }

    pub fn push_transcript(&self, text: &str) {
        let previous = self.latest.text().to_string();
        let had_previous = self.copy_latest.is_sensitive();
        self.latest.set_label(text);
        self.latest.remove_css_class("dim-label");
        self.copy_latest.set_sensitive(true);
        self.set_partial("");
        if had_previous && !previous.is_empty() {
            self.add_history(&previous);
        }
    }

    fn add_history(&self, text: &str) {
        let time = glib::DateTime::now_local()
            .and_then(|t| t.format("%H:%M"))
            .map(|s| s.to_string())
            .unwrap_or_default();
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(text).as_str())
            .title_lines(3)
            .subtitle(time)
            .css_classes(["history-row"])
            .build();
        let copy = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Copy")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let owned = text.to_string();
        let toasts = self.toasts.clone();
        copy.connect_clicked(move |button| {
            button.clipboard().set_text(&owned);
            toasts.add_toast(adw::Toast::builder().title("Copied").timeout(2).build());
        });
        row.add_suffix(&copy);
        // Newest first, and only the last twenty: this is a glance at what
        // just happened, not an archive.
        let mut rows = self.history_rows.borrow_mut();
        for r in rows.iter() {
            self.history.remove(r);
        }
        rows.insert(0, row);
        rows.truncate(20);
        for r in rows.iter() {
            self.history.add(r);
        }
        self.history.set_visible(true);
    }

    pub fn set_devices(&self, names: &[String], selected: &str) {
        self.updating.set(true);
        let mut items = vec!["System default".to_string()];
        items.extend(names.iter().cloned());
        let list = gtk::StringList::new(&items.iter().map(String::as_str).collect::<Vec<_>>());
        self.device_row.set_model(Some(&list));
        let index = names
            .iter()
            .position(|n| n == selected)
            .map(|i| i + 1)
            .unwrap_or(0);
        self.device_row.set_selected(index as u32);
        *self.device_names.borrow_mut() = names.to_vec();
        self.updating.set(false);
    }

    pub fn set_engine(&self, text: &str) {
        self.engine_label.set_label(text);
    }

    pub fn refresh_models(&self, settings: &Settings, downloads: &HashMap<String, DownloadState>) {
        for (filename, row) in &self.model_rows {
            let state = downloads.get(*filename).cloned().unwrap_or_default();
            row.update(settings.model == *filename, &state);
        }
        let multilingual = catalog::find(&settings.model).is_some_and(|m| m.multilingual);
        self.language_row.set_sensitive(multilingual);
        self.language_row.set_subtitle(if multilingual {
            ""
        } else {
            "English — the model in use only knows English"
        });
    }
}

/// `<Control><Super>space` or "Ctrl+Super+Space" → "Ctrl + Super + Space".
/// GNOME returns a readable description already; other portals return the
/// accelerator string, so both are tidied into one look. Pure string work,
/// so it is testable without a display.
pub fn pretty_shortcut(raw: &str) -> String {
    let raw = raw.trim();
    if !raw.starts_with('<') {
        return raw
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" + ");
    }
    let mut parts = Vec::new();
    let mut rest = raw;
    while let Some(stripped) = rest.strip_prefix('<') {
        let Some(end) = stripped.find('>') else { break };
        let name = match stripped[..end].to_ascii_lowercase().as_str() {
            "control" | "ctrl" | "primary" => "Ctrl".to_string(),
            "super" | "meta" => "Super".to_string(),
            "alt" | "mod1" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            other => capitalise(other),
        };
        parts.push(name);
        rest = &stripped[end + 1..];
    }
    if !rest.is_empty() {
        parts.push(capitalise(rest));
    }
    parts.join(" + ")
}

fn capitalise(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Model rows
// ---------------------------------------------------------------------------

struct ModelRow {
    row: adw::ActionRow,
    in_use: gtk::Label,
    use_button: gtk::Button,
    download: gtk::Button,
    cancel: gtk::Button,
    progress: gtk::ProgressBar,
    model: &'static Model,
}

impl ModelRow {
    fn new(model: &'static Model, send: Rc<dyn Fn(Msg)>) -> ModelRow {
        let row = adw::ActionRow::builder()
            .title(model.title)
            .subtitle(model.detail)
            .subtitle_lines(2)
            .build();
        let size = gtk::Label::builder()
            .label(model.size_label())
            .css_classes(["model-size"])
            .valign(gtk::Align::Center)
            .build();
        let in_use = gtk::Label::builder()
            .label("IN USE")
            .css_classes(["tag"])
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let use_button = gtk::Button::builder()
            .label("Use")
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let download = gtk::Button::builder()
            .icon_name("folder-download-symbolic")
            .tooltip_text("Download")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let progress = gtk::ProgressBar::builder()
            .valign(gtk::Align::Center)
            .width_request(90)
            .visible(false)
            .build();
        let cancel = gtk::Button::builder()
            .icon_name("process-stop-symbolic")
            .tooltip_text("Cancel")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .visible(false)
            .build();
        if model.filename == catalog::DEFAULT_MODEL {
            let tag = gtk::Label::builder()
                .label("RECOMMENDED")
                .css_classes(["tag", "neutral"])
                .valign(gtk::Align::Center)
                .build();
            row.add_suffix(&tag);
        }
        row.add_suffix(&size);
        row.add_suffix(&progress);
        row.add_suffix(&in_use);
        row.add_suffix(&use_button);
        row.add_suffix(&download);
        row.add_suffix(&cancel);
        let filename = model.filename.to_string();
        {
            let (send, f) = (send.clone(), filename.clone());
            use_button.connect_clicked(move |_| send(Msg::SetModel(f.clone())));
        }
        {
            let (send, f) = (send.clone(), filename.clone());
            download.connect_clicked(move |_| send(Msg::DownloadModel(f.clone())));
        }
        {
            let (send, f) = (send.clone(), filename);
            cancel.connect_clicked(move |_| send(Msg::CancelDownload(f.clone())));
        }
        ModelRow {
            row,
            in_use,
            use_button,
            download,
            cancel,
            progress,
            model,
        }
    }

    fn update(&self, selected: bool, state: &DownloadState) {
        let installed = self.model.is_installed();
        let running = matches!(state, DownloadState::Running(_));
        self.in_use.set_visible(installed && selected);
        self.use_button.set_visible(installed && !selected);
        self.download.set_visible(!installed && !running);
        self.cancel.set_visible(running);
        self.progress.set_visible(running);
        if let DownloadState::Running(fraction) = state {
            self.progress.set_fraction(*fraction);
        }
        match state {
            DownloadState::Failed(message) => self.row.set_subtitle(message),
            _ => self.row.set_subtitle(self.model.detail),
        }
    }
}

// ---------------------------------------------------------------------------
// The orb
// ---------------------------------------------------------------------------

struct OrbState {
    look: Look,
    /// Where the level is heading, 0–1, from the core's `level` events.
    target: f64,
    /// What is drawn: instant attack, gradual release, like a real meter.
    shown: f64,
    ceiling: f64,
    phase: f64,
    last: i64,
}

impl Default for OrbState {
    fn default() -> Self {
        OrbState {
            look: Look::Idle,
            target: 0.0,
            shown: 0.0,
            ceiling: 900.0,
            phase: 0.0,
            last: 0,
        }
    }
}

fn orb_widget(state: Rc<RefCell<OrbState>>) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::builder()
        .content_width(200)
        .content_height(200)
        .halign(gtk::Align::Center)
        .build();
    let segments = parse_path(MARK_PATH);
    {
        let state = state.clone();
        area.set_draw_func(move |area, cr, width, height| {
            let s = state.borrow();
            draw_orb(cr, area, width as f64, height as f64, &s, &segments);
        });
    }
    area.add_tick_callback(move |area, clock| {
        let mut s = state.borrow_mut();
        let now = clock.frame_time();
        let dt = if s.last == 0 {
            0.016
        } else {
            ((now - s.last) as f64 / 1e6).min(0.1)
        };
        s.last = now;
        let before = (s.shown, s.phase);
        s.shown = if s.target > s.shown {
            s.target
        } else {
            (s.shown - dt * 1.6).max(s.target)
        };
        if matches!(s.look, Look::Thinking | Look::Listening) {
            s.phase = (s.phase + dt) % 1000.0;
        }
        if (s.shown, s.phase) != before {
            area.queue_draw();
        }
        glib::ControlFlow::Continue
    });
    area
}

fn draw_orb(
    cr: &gtk::cairo::Context,
    area: &gtk::DrawingArea,
    width: f64,
    height: f64,
    s: &OrbState,
    mark: &[Segment],
) {
    let (cx, cy) = (width / 2.0, height / 2.0);
    let radius = width.min(height) * 0.30;
    let fg = area.color();
    let brand = (
        0xF5 as f64 / 255.0,
        0x8B as f64 / 255.0,
        0x2E as f64 / 255.0,
    );
    let error = (
        0xE0 as f64 / 255.0,
        0x1B as f64 / 255.0,
        0x24 as f64 / 255.0,
    );

    match s.look {
        Look::Listening => {
            // Two halos that breathe with the voice. Sized off `shown`, which
            // rises instantly and falls slowly, so speech reads as a swell
            // rather than a flicker.
            let level = s.shown;
            let breathe = (s.phase * 2.2).sin() * 0.5 + 0.5;
            for (grow, alpha) in [(0.62, 0.14), (0.34, 0.24)] {
                let r = radius * (1.0 + 0.06 + grow * level + 0.03 * breathe);
                cr.arc(cx, cy, r, 0.0, 2.0 * PI);
                cr.set_source_rgba(brand.0, brand.1, brand.2, alpha);
                let _ = cr.fill();
            }
        }
        Look::Thinking => {
            cr.set_line_width(radius * 0.07);
            cr.set_line_cap(gtk::cairo::LineCap::Round);
            cr.arc(cx, cy, radius * 1.18, 0.0, 2.0 * PI);
            cr.set_source_rgba(brand.0, brand.1, brand.2, 0.15);
            let _ = cr.stroke();
            let start = s.phase * 2.0 * PI * 0.9;
            cr.arc(cx, cy, radius * 1.18, start, start + PI * 0.55);
            cr.set_source_rgba(brand.0, brand.1, brand.2, 0.9);
            let _ = cr.stroke();
        }
        Look::Idle | Look::Error => {
            cr.set_line_width(1.5);
            cr.arc(cx, cy, radius * 1.12, 0.0, 2.0 * PI);
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.08);
            let _ = cr.stroke();
        }
    }

    // The disc.
    let (top, bottom, mark_rgba) = match s.look {
        Look::Idle => (
            (fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.05),
            (fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.09),
            (brand.0, brand.1, brand.2, 1.0),
        ),
        Look::Error => (
            (error.0, error.1, error.2, 0.16),
            (error.0, error.1, error.2, 0.26),
            (error.0, error.1, error.2, 1.0),
        ),
        Look::Listening | Look::Thinking => (
            (
                0xF7 as f64 / 255.0,
                0x99 as f64 / 255.0,
                0x4A as f64 / 255.0,
                1.0,
            ),
            (
                0xE0 as f64 / 255.0,
                0x71 as f64 / 255.0,
                0x1C as f64 / 255.0,
                1.0,
            ),
            (1.0, 1.0, 1.0, 1.0),
        ),
    };
    let gradient = gtk::cairo::LinearGradient::new(cx, cy - radius, cx, cy + radius);
    gradient.add_color_stop_rgba(0.0, top.0, top.1, top.2, top.3);
    gradient.add_color_stop_rgba(1.0, bottom.0, bottom.1, bottom.2, bottom.3);
    cr.arc(cx, cy, radius, 0.0, 2.0 * PI);
    let _ = cr.set_source(&gradient);
    let _ = cr.fill();

    // The mark, centred. Its path box is 59.9 × 45.0 (raneen-r.svg).
    let scale = radius * 1.05 / 59.9;
    let _ = cr.save();
    cr.translate(
        cx - 59.9 * scale / 2.0,
        cy - 45.0 * scale / 2.0 + radius * 0.02,
    );
    cr.scale(scale, scale);
    for segment in mark {
        match *segment {
            Segment::Move(x, y) => cr.move_to(x, y),
            Segment::Curve(a, b, c, d, e, f) => cr.curve_to(a, b, c, d, e, f),
            Segment::Close => cr.close_path(),
        }
    }
    cr.set_source_rgba(mark_rgba.0, mark_rgba.1, mark_rgba.2, mark_rgba.3);
    let _ = cr.fill();
    let _ = cr.restore();
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Segment {
    Move(f64, f64),
    Curve(f64, f64, f64, f64, f64, f64),
    Close,
}

/// The mark's path uses only absolute `M`, `C` and `z`, so this is all the
/// SVG path grammar it needs — not a general parser, and it says so by
/// skipping anything else.
fn parse_path(d: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    let tokens = d
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty());
    let mut command = 'M';
    let mut numbers: Vec<f64> = Vec::new();
    for token in tokens {
        if let Some(c) = token.chars().next().filter(|c| c.is_ascii_alphabetic()) {
            command = c;
            if c == 'z' || c == 'Z' {
                out.push(Segment::Close);
            }
            continue;
        }
        let Ok(value) = token.parse::<f64>() else {
            continue;
        };
        numbers.push(value);
        match (command, numbers.len()) {
            ('M', 2) => {
                out.push(Segment::Move(numbers[0], numbers[1]));
                numbers.clear();
            }
            ('C', 6) => {
                out.push(Segment::Curve(
                    numbers[0], numbers[1], numbers[2], numbers[3], numbers[4], numbers[5],
                ));
                numbers.clear();
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_parses_into_one_closed_shape() {
        let segments = parse_path(MARK_PATH);
        assert!(matches!(segments.first(), Some(Segment::Move(..))));
        assert_eq!(segments.last(), Some(&Segment::Close));
        // raneen-r.svg: one move, 22 curves, one close.
        assert_eq!(segments.len(), 24);
    }

    #[test]
    fn shortcuts_read_the_same_whichever_way_the_portal_spells_them() {
        assert_eq!(pretty_shortcut("Ctrl+Super+Space"), "Ctrl + Super + Space");
        assert_eq!(
            pretty_shortcut("<Control><Super>space"),
            "Ctrl + Super + Space"
        );
        assert_eq!(pretty_shortcut("<Shift><Alt>F9"), "Shift + Alt + F9");
    }
}
